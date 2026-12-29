use super::tests_support::redirect_component_env;
use super::{load_manifest, media_component_dir, write_notice};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

// 覆盖 T-06：内置清单必须可解析（媒体段退役后仅存 xberg 段）。
#[test]
fn manifest_parses_with_xberg_segment_only() {
    let manifest = load_manifest().expect("内置资产清单必须可解析");
    assert!(
        !manifest.xberg.members.is_empty(),
        "xberg 固定版本成员清单不得为空"
    );
}

#[test]
fn media_readiness_ignores_missing_document_models() {
    let guard = redirect_component_env();
    let component = install_component(&guard);
    // install_component 只建 media_component_dir 在位校验所需文件；
    // 清单成员检查还要求根级通用成员（engine 运行库与许可），一并补齐。
    for extra in [
        "onnxruntime.dll",
        "onnxruntime_providers_shared.dll",
        "LICENSE",
        "THIRD_PARTY_LICENSES.md",
        "MSVCP140.dll",
        "MSVCP140_1.dll",
        "VCRUNTIME140.dll",
        "VCRUNTIME140_1.dll",
        "ffmpeg/LICENSE.txt",
        "sherpa-onnx/LICENSE",
    ] {
        fs::write(component.join(extra), b"stub").expect("预置通用成员");
    }
    // 前置：媒体场景成员齐备，文档场景成员（models/models--… 文档模型）缺位。
    assert!(
        super::validate_media().is_ok(),
        "前置：媒体组件就绪（组件目录 {}）：{:?}",
        component.display(),
        super::validate_media()
    );
    assert!(super::validate_runtime_dir(&component).unwrap_err().contains("models"));
}

/// 搭建组件在位校验所需的完整文件树（存在性校验，内容任意）。
/// 目录名与真实清单的推理组件 tag 保持一致（清单未接线时回退固定名），
/// 与 `resolve_xberg_component` 的解析规则同步。
fn install_component(guard: &super::tests_support::ComponentGuard) -> PathBuf {
    let base = guard.root.path();
    let tag = load_manifest()
        .ok()
        .and_then(|manifest| manifest.xberg_inference.map(|inference| inference.tag))
        .unwrap_or_else(|| "vtest".to_string());
    let component = base.join("xberg-inference").join(tag);
    let files = [
        "xberg.exe",
        "models/sense_voice_zh_en_ja_ko_yue_2024_07_17/model.int8.onnx",
        "models/sense_voice_zh_en_ja_ko_yue_2024_07_17/tokens.txt",
        "models/vad/silero_vad.onnx",
        "sherpa-onnx/sherpa-onnx-c-api.dll",
        "sherpa-onnx/sherpa-onnx-cxx-api.dll",
        "sherpa-onnx/onnxruntime.dll",
        "sherpa-onnx/onnxruntime_providers_shared.dll",
        "ffmpeg/avutil-61.dll",
        "ffmpeg/swresample-7.dll",
        "ffmpeg/avcodec-63.dll",
        "ffmpeg/avformat-63.dll",
    ];
    for file in files {
        let target = component.join(file);
        fs::create_dir_all(target.parent().expect("组件路径有父目录")).expect("创建组件目录");
        fs::write(&target, b"x").expect("预置组件文件");
    }
    guard.set_runtime_dir(&component);
    component
}

// 覆盖 T-05/T-06（XB-01/XB-12）：媒体组件按在位校验，齐全时返回组件目录。
#[test]
fn media_component_ready_returns_component_dir() {
    let guard = redirect_component_env();
    let component = install_component(&guard);
    let resolved = media_component_dir().expect("齐全组件应通过在位校验");
    assert_eq!(resolved, component);
}

// 覆盖 T-06：组件不完整时明确指出缺失项，不执行不完整环境。
#[test]
fn media_component_incomplete_reports_missing_file() {
    let guard = redirect_component_env();
    let component = install_component(&guard);
    fs::remove_file(component.join("ffmpeg").join("avcodec-63.dll")).expect("删除一个 DLL");
    let error = media_component_dir().expect_err("不完整组件必须失败");
    assert!(
        error.contains("avcodec-63.dll"),
        "错误应指出缺失文件：{error}"
    );
    assert!(
        error.contains("推理组件不完整"),
        "错误应说明组件不完整：{error}"
    );
}

// 覆盖 T-05：设置页保存的本地目录即组件目录（2026-10-04 起组件目录只能
// 经配置页保存或产品内下载，环境变量覆盖已删除）；缺媒体模型时明确指出
// 缺失项，不执行不完整环境。
#[test]
fn media_component_saved_dir_points_at_local_tree() {
    let guard = redirect_component_env();
    let external = guard.root.path().join("external-component");
    fs::create_dir_all(&external).expect("创建外部组件目录");
    fs::write(external.join("xberg.exe"), b"x").expect("预置外部组件文件");
    guard.set_runtime_dir(&external);
    let resolved = media_component_dir().expect_err("外部树缺模型时必须指出缺失项");
    assert!(resolved.contains("model.int8.onnx"), "{resolved}");
}

// 覆盖 XB-19：保存共享目录时不强制其他场景的模型就绪；每个功能仅在自身
// 启动前按场景检查。即使目录缺少截图和媒体模型，文档所需成员齐全也可保存。
#[test]
fn save_runtime_dir_allows_other_scenarios_to_be_unready() {
    let guard = redirect_component_env();
    let manifest = load_manifest().expect("内置清单必须可解析");
    let engine = tempfile::tempdir().expect("创建自选引擎目录");
    for member in &manifest.xberg.members {
        if !jchtools_xberg::xberg_runtime::asset_for_scenario(&member.path, "document") {
            continue;
        }
        let path = engine.path().join(&member.path);
        fs::create_dir_all(path.parent().expect("成员路径有父目录")).expect("创建成员父目录");
        fs::write(&path, format!("stub-{}", member.path)).expect("写入成员桩文件");
    }

    jchtools_xberg::xberg_runtime::validate_assets(engine.path(), "document")
        .expect("文档场景成员齐全");
    assert!(
        jchtools_xberg::xberg_runtime::validate_assets(engine.path(), "snapshot").is_err(),
        "缺截图模型时截图场景应仍未就绪"
    );
    assert!(
        jchtools_xberg::xberg_runtime::validate_assets(engine.path(), "media").is_err(),
        "缺媒体模型时媒体场景应仍未就绪"
    );

    super::save_runtime_dir(engine.path()).expect("文档可用的自选目录必须可保存");
    let notice = guard
        .root
        .path()
        .join("licenses")
        .join("THIRD_PARTY_NOTICES.md");
    assert!(
        notice.is_file(),
        "保存自选目录后必须写入 notice：{}",
        notice.display()
    );
    assert!(
        super::readiness().is_ok(),
        "保存自选目录即应满足文档场景 readiness：{:?}",
        super::readiness()
    );
}

// 覆盖 T-06/XB-10（回归：清单 xberg 与 xberg_inference 两段的
// tag/URL/大小/SHA-256 四值重复但各段独立校验——漂移会让设置页下载与
// 媒体成员校验口径分叉；交叉校验必须在漂移时报错，不能静默放行）。
#[test]
fn manifest_cross_segment_drift_is_rejected() {
    let mark = "\"xberg_inference\"";
    let tamper = |from: &str, to: &str| {
        let position = super::MANIFEST.find(mark).expect("内置清单包含推理段");
        let (head, tail) = super::MANIFEST.split_at(position);
        format!("{head}{}", tail.replacen(from, to, 1))
    };
    // tag 漂移（换成另一合法形态 tag，先通过单段校验再触发段间校验）。
    let tampered = tamper(super::XBERG_TAG, "v2026.10.9-9999-run99.1");
    let error = super::parse_manifest(&tampered).expect_err("推理段 tag 漂移必须报错");
    assert!(
        error.contains("不一致"),
        "错误应说明段间元数据不一致：{error}"
    );
    // sha256 漂移（等长 64 位十六进制，单段长度检查照常通过）。
    let sha = load_manifest()
        .expect("内置清单必须可解析")
        .xberg
        .archive_sha256
        .clone();
    let tampered = tamper(&sha, &"0".repeat(64));
    assert!(
        super::parse_manifest(&tampered).is_err(),
        "推理段 sha256 漂移必须报错"
    );
    // 对照：内置清单两段一致，必须照常通过。
    super::parse_manifest(super::MANIFEST).expect("内置清单两段一致必须通过");
}

#[test]
fn notice_lists_only_xberg_licenses() {
    let manifest = load_manifest().expect("内置资产清单必须可解析");
    let root = tempfile::tempdir().expect("创建测试目录");
    let notice = root.path().join("THIRD_PARTY_NOTICES.md");
    write_notice(&notice, &manifest).expect("写入 notice");
    let text = fs::read_to_string(&notice).expect("读取 notice");
    assert!(text.contains("Xberg CLI"), "应包含 Xberg CLI 条目：{text}");
    assert!(
        !text.contains("SenseVoice INT8"),
        "媒体模型许可条目已退役，不得出现：{text}"
    );
}

// 覆盖 T-06/XB-20：GUI 与后台同时修复缺失 notice，不得互相替换目录或留下截断成品。
#[test]
fn concurrent_notice_repairs_publish_one_complete_notice() {
    let guard = redirect_component_env();
    let expected = guard.root.path().join("expected-notice.md");
    write_notice(&expected, &load_manifest().unwrap()).unwrap();
    let target = guard.root.path().join("licenses/THIRD_PARTY_NOTICES.md");
    let start = std::sync::Arc::new(std::sync::Barrier::new(32));
    let workers: Vec<_> = (0..32)
        .map(|_| {
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                super::ensure_document_notice()
            })
        })
        .collect();
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert!(
        results.iter().all(Result::is_ok),
        "并发许可证修复失败：{results:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), fs::read(&expected).unwrap());
}

#[test]
fn shared_notice_uses_app_state_assets_and_keeps_the_legacy_notice_untouched() {
    let state = tempfile::tempdir().unwrap();
    let old = state.path().join("markdown-assets/licenses");
    fs::create_dir_all(&old).unwrap();
    let legacy = old.join("THIRD_PARTY_NOTICES.md");
    fs::write(&legacy, b"legacy notice").unwrap();
    let assets = super::manifest::asset_root_with(None, || Ok(state.path().to_path_buf())).unwrap();
    super::ensure_document_notice_in(&assets).unwrap();
    assert!(fs::read_to_string(state.path().join("assets/xberg/licenses/THIRD_PARTY_NOTICES.md"))
        .unwrap()
        .contains("Xberg CLI"));
    assert_eq!(fs::read(legacy).unwrap(), b"legacy notice");
}

#[test]
fn notice_publisher_losing_a_race_preserves_the_winners_notice_and_sibling_license() {
    let root = tempfile::tempdir().unwrap();
    let licenses = root.path().join("licenses");
    fs::create_dir(&licenses).unwrap();
    let sibling = licenses.join("component-license.txt");
    fs::write(&sibling, b"separate component license").unwrap();
    let winner = "notice already written by another worker";
    super::runtime::ensure_document_notice_with(root.path(), |prepared, target| {
        assert!(fs::read_to_string(prepared)?.contains("Xberg CLI"));
        fs::write(target, winner)?;
        crate::asset_util::publish_new_file(prepared, target)
    })
    .unwrap();
    assert_eq!(
        fs::read_to_string(licenses.join("THIRD_PARTY_NOTICES.md")).unwrap(),
        winner
    );
    assert_eq!(fs::read(sibling).unwrap(), b"separate component license");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[cfg(windows)]
#[test]
fn notice_publish_survives_a_locked_temporary_file() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let mut file = None;
    super::runtime::ensure_document_notice_with(root.path(), |prepared, target| {
        crate::asset_util::publish_new_file(prepared, target)?;
        let locked = prepared.with_extension("lock");
        fs::write(&locked, b"locked")?;
        file = Some(fs::OpenOptions::new().read(true).share_mode(3).open(locked)?);
        Ok(())
    })
    .unwrap();
    drop(file);
    let notice = root.path().join("licenses/THIRD_PARTY_NOTICES.md");
    let original = fs::read_to_string(&notice).unwrap();
    assert!(original.contains("Xberg CLI"));
    let remaining = fs::read_dir(root.path())
        .unwrap()
        .any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with(".notice-staging-"));
    assert!(remaining, "the open handle must actually prevent staging removal");
    super::ensure_document_notice_in(root.path()).unwrap();
    assert_eq!(fs::read_to_string(notice).unwrap(), original);
}

// ── B-1/B-2：staging 清理降级与残留兜底清理 ──

// 覆盖 B-1：staging 清理失败时，已成功的关键变更不得被误报为失败（生产
// 触发：防护软件/索引器短暂持有 staging 内文件句柄；gui.rs 的保存链路还
// 会把误报转化为 convert_runtime_confirmed=false）。注入方式：staging
// 路径本身是普通文件时 remove_dir_all 确定性失败，无需平台句柄。
#[test]
fn finalize_staging_cleanup_failure_downgrades_to_warning() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let staging = root.path().join(".staging-fake");
    fs::write(&staging, b"not-a-dir").expect("把 staging 预置为文件");
    let mut warnings = Vec::new();
    let mut progress = |message: String| warnings.push(message);

    let result = super::finalize_staging(Ok(()), &staging, &mut progress);

    assert!(result.is_ok(), "清理失败不得吞掉成功结果：{result:?}");
    assert_eq!(
        warnings
            .iter()
            .filter(|message| message.contains("警告：清理初始化临时目录失败"))
            .count(),
        1,
        "应恰好发出一条清理失败警告：{warnings:?}"
    );
}

// 覆盖 B-1 配套不变量：主结果失败时，清理失败不得覆盖原始错误
//（本用例为守护性断言，修复前后都应通过）。
#[test]
fn finalize_staging_keeps_original_error_over_cleanup_failure() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let staging = root.path().join(".staging-fake");
    fs::write(&staging, b"not-a-dir").expect("把 staging 预置为文件");
    let mut progress = |_message: String| {};

    let result = super::finalize_staging(Err("原始失败".to_string()), &staging, &mut progress);

    assert_eq!(
        result.expect_err("原始错误必须保留"),
        "原始失败",
        "清理失败不得覆盖原始错误"
    );
}

// 覆盖 B-2：历史残留的 .staging-* 目录必须在 initialize 入口被兜底清理。
// 残留来源：readiness 提前返回、取消后清理失败、进程崩溃——修复前仅当次
// 收尾清理，入口不清理任何残留（残留单个可超 1GB）。
#[test]
fn initialize_cleans_stale_staging_residue_at_entry() {
    let guard = redirect_component_env();
    let root = guard.root.path();
    let residue = root.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
    let unknown = root.join(".staging-user-data");
    fs::create_dir(&unknown).unwrap();
    fs::write(unknown.join("keep"), b"work").unwrap();
    fs::create_dir_all(residue.join("xberg-inference")).expect("预置残留目录");
    fs::write(
        residue.join("xberg-inference").join("download.zip"),
        b"residue",
    )
    .expect("预置残留文件");

    let cancel = AtomicBool::new(false);
    // 后续阶段会因尚未下载 Xberg 功能组件而失败；本用例只断言入口清理。
    let _ = super::initialize(&cancel, |_message: String| {});

    assert!(
        !residue.exists(),
        "残留 staging 目录必须在 initialize 入口被兜底清理（B-2）"
    );
    assert_eq!(fs::read(unknown.join("keep")).unwrap(), b"work");
}

// 覆盖 B-2：单个残留目录清理失败（如被防护软件锁定）必须跳过继续，不得
// 影响其余残留清理，也不得让初始化整体失败。注入方式：对残留内文件持有
// 无 FILE_SHARE_DELETE 的句柄，remove_dir_all 稳定失败（目录不涉及改名，
// 句柄方案可行；对照 asset_util 的目录原子替换用例）。
// 平台门禁原因：共享模式句柄为 Windows 独有注入；无门禁的入口清理用例
// 覆盖主路径（本项目按 P-07 仅支持 Windows，门禁不影响生产平台覆盖）。
#[cfg(windows)]
#[test]
fn initialize_skips_undeletable_stale_staging_and_continues() {
    let guard = redirect_component_env();
    let root = guard.root.path();
    let locked_name = format!(".staging-{}", uuid::Uuid::new_v4().simple());
    let locked = root.join(&locked_name);
    fs::create_dir_all(&locked).expect("预置被锁残留目录");
    fs::write(locked.join("inner.txt"), b"x").expect("预置锁定文件");
    let normal = root.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&normal).expect("预置普通残留目录");
    fs::write(normal.join("inner.txt"), b"x").expect("预置普通残留文件");
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(locked.join("inner.txt"))
            .expect("持有无共享删除句柄");

        let cancel = AtomicBool::new(false);
        let _ = super::initialize(&cancel, |_message: String| {});
    }
    assert!(!normal.exists(), "普通残留必须被清理");
    assert!(
        locked.exists(),
        "被锁残留必须跳过（清理尽力而为，不阻塞初始化）"
    );
    let remaining: Vec<String> = fs::read_dir(root)
        .expect("枚举资产根")
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .into_string()
                .ok()
                .filter(|name| name.starts_with(".staging-"))
        })
        .collect();
    assert_eq!(
        remaining,
        vec![locked_name],
        "除被锁残留外不得留下其他 .staging-* 条目"
    );
}

#[test]
fn initialization_never_reclaims_staging_when_its_lock_location_is_unknown() {
    let guard = redirect_component_env();
    let root = guard.root.path();
    let staging = root.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir(&staging).unwrap();
    let blocker = root.join("initialization.lock");
    fs::create_dir(&blocker).unwrap();
    fs::write(blocker.join("keep"), b"not a lease").unwrap();
    assert!(super::initialize(&AtomicBool::new(false), |_| {})
        .unwrap_err()
        .contains("打开共享资产初始化锁失败"));
    assert!(staging.is_dir());
    assert_eq!(fs::read(blocker.join("keep")).unwrap(), b"not a lease");
}

#[test]
fn another_initialization_cannot_reclaim_live_staging() {
    let guard = redirect_component_env();
    let root = guard.root.path();
    let staging = root.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir(&staging).unwrap();
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(root.join("initialization.lock"))
        .unwrap();
    lease.try_lock().unwrap();
    assert!(super::initialize(&AtomicBool::new(false), |_| {})
        .unwrap_err()
        .contains("初始化尚未空闲"));
    assert!(staging.is_dir());
    drop(lease);
    let _ = super::initialize(&AtomicBool::new(false), |_| {});
    assert!(!staging.exists());
}

// 覆盖 T-05：已就绪环境也必须响应预置取消，不能显示初始化成功。
#[test]
fn initialize_cancelled_ready_runtime_reports_cancel() {
    let guard = redirect_component_env();
    let runtime = guard.root.path().join("runtime");
    for member in load_manifest().expect("读取清单").xberg.members {
        if !jchtools_xberg::xberg_runtime::asset_for_scenario(&member.path, "document") {
            continue;
        }
        let target = runtime.join(&member.path);
        fs::create_dir_all(target.parent().expect("成员父目录")).expect("创建成员目录");
        fs::write(target, b"replaced-engine").expect("预置成员");
    }
    super::save_runtime_dir(&runtime).expect("保存就绪运行目录");
    super::readiness().expect("前置：文档环境已就绪");
    let mut messages = Vec::new();
    let result = super::initialize(&AtomicBool::new(true), |message| messages.push(message));
    assert!(
        result.is_err(),
        "预置取消必须返回取消状态，不能报告就绪成功：{result:?}"
    );
    assert!(result.expect_err("取消结果").contains("取消"));
    assert!(
        messages.is_empty(),
        "预置取消不得发出初始化成功进度：{messages:?}"
    );
}

// 覆盖 B-2 扩展：save_runtime_dir 写入失败/崩溃残留的
// .xberg-runtime-path.txt.<uuid> 临时文件必须在 initialize 入口被兜底清扫
//——修复前入口只清 .staging-*，该残留永久滞留；.old-* 备份不在清扫范围
//（由原子替换路径管理），必须保留。
#[test]
fn initialize_cleans_stale_runtime_selection_residue_at_entry() {
    let guard = redirect_component_env();
    let root = guard.root.path();
    fs::create_dir_all(root).expect("预置资产根目录");
    let residue = root.join(format!(".xberg-runtime-path.txt.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&residue, b"C:\\xberg\n").expect("预置运行目录残留临时文件");
    let keep_backup = root.join(".old-deadbeef");
    fs::create_dir_all(&keep_backup).expect("预置旧备份残留");

    let cancel = AtomicBool::new(false);
    // 后续阶段会因尚未下载 Xberg 功能组件而失败；本用例只断言入口清理。
    let _ = super::initialize(&cancel, |_message: String| {});

    assert!(
        !residue.exists(),
        "残留的 .xberg-runtime-path.txt.* 临时文件必须在 initialize 入口被兜底清理（B-2）"
    );
    assert!(
        keep_backup.exists(),
        ".old-* 备份不在初始化入口清扫范围（由原子替换路径管理），必须保留"
    );
}

// ── C-2（markdown 侧）：readiness 的推理包成员检查与组件目录解析同源 ──

// 覆盖 C-2（markdown 侧；XB-09 2026-10-02 修订后的存在性口径）：设置页
// 保存的组件目录下，推理组件成员检查必须基于 resolve_xberg_component
// 解析出的组件目录，而非资产根相对路径。覆盖树内全部 media 成员以桩字节
// （与清单摘要不同）在场：存在性口径下必须通过——资产根下无任何组件文件，
// 若校验仍走资产根相对路径或仍比对摘要则必失败，一次断言同时钉住两条口径；
// 删除成员后错误基于保存目录点名缺失项。
#[test]
fn readiness_inference_pack_honors_configured_component_dir() {
    let guard = redirect_component_env();
    let external = guard.root.path().join("external-component");
    let manifest = load_manifest().expect("内置清单必须可解析");
    let inference = manifest
        .xberg_inference
        .as_ref()
        .expect("内置清单已接入推理组件段");
    for member in &inference.members {
        if !jchtools_xberg::xberg_runtime::asset_for_scenario(&member.install_path, "media") {
            continue;
        }
        let target = external.join(&member.install_path);
        fs::create_dir_all(target.parent().expect("成员路径有父目录")).expect("创建覆盖树成员目录");
        fs::write(&target, b"replaced-engine").expect("预置桩成员（字节与清单不同）");
    }
    fs::write(external.join("xberg.exe"), b"engine").expect("预置引擎文件供设置链校验");
    guard.set_runtime_dir(&external);

    super::readiness_inference_pack(&manifest)
        .expect("桩字节成员应通过存在性检查（替换引擎免摘要校验）");

    fs::remove_file(external.join("models").join("vad").join("silero_vad.onnx"))
        .expect("删除一个媒体模型");
    let error = super::readiness_inference_pack(&manifest)
        .expect_err("缺失成员必须失败");
    assert!(
        error.contains("silero_vad.onnx") && error.contains("缺失"),
        "错误应基于保存目录点名缺失成员：{error}"
    );
}

// 覆盖 T-06（XB-09）：已下载的 Xberg 运行目录只做 document 场景成员
// 存在性检查；文件被用户替换为不同字节仍须放行，缺失时明确指认成员。
#[test]
fn validate_runtime_dir_presence_only_accepts_replaced_engine() {
    let temp = tempfile::tempdir().expect("创建测试目录");
    let root = temp.path();
    let manifest = load_manifest().expect("内置清单必须可解析");
    for member in &manifest.xberg.members {
        let target = root.join(&member.path);
        fs::create_dir_all(target.parent().expect("成员路径有父目录")).expect("创建成员目录");
        fs::write(&target, b"replaced-engine").expect("预置成员（字节与清单不同）");
    }
    super::validate_runtime_dir(root).expect("替换引擎文件后应放行（运行时不比对摘要）");

    fs::remove_file(root.join("xberg.exe")).expect("删除引擎文件");
    let error = super::validate_runtime_dir(root).expect_err("成员缺失必须报错");
    assert!(
        error.contains("xberg.exe") && error.contains("缺失"),
        "错误应指认缺失成员：{error}"
    );
}

#[test]
fn manifest_tamper_branches_are_rejected() {
    fn tampered(mutate: impl FnOnce(&mut serde_json::Value)) -> Result<(), String> {
        let mut value: serde_json::Value =
            serde_json::from_str(super::MANIFEST).expect("内置清单必须是合法 JSON");
        mutate(&mut value);
        super::parse_manifest(&value.to_string()).map(|_| ())
    }
    assert!(tampered(|value| value["schema_version"] = serde_json::json!(2)).is_err());
    assert!(
        tampered(|value| value["xberg"]["tag"] = serde_json::json!("v2099.1"))
            .unwrap_err()
            .contains("不一致")
    );
    assert!(tampered(|value| value["xberg"]["archive_url"] = serde_json::json!("")).is_err());
    assert!(tampered(|value| value["xberg"]["archive_size_bytes"] = serde_json::json!(0)).is_err());
    assert!(
        tampered(|value| value["xberg"]["archive_sha256"] = serde_json::json!("short")).is_err()
    );
    assert!(
        tampered(|value| value["xberg"]["members"][0]["path"] = serde_json::json!("../evil"))
            .is_err()
    );
    assert!(
        tampered(|value| value["xberg_inference"]["tag"] = serde_json::json!("bad/tag")).is_err()
    );
    assert!(tampered(|value| value["xberg_inference"]["url"] = serde_json::json!("")).is_err());
    assert!(
        tampered(|value| value["xberg_inference"]["size_bytes"] = serde_json::json!(0)).is_err()
    );
    assert!(
        tampered(|value| value["xberg_inference"]["sha256"] = serde_json::json!("short")).is_err()
    );
    assert!(
        tampered(|value| value["xberg_inference"]["members"] = serde_json::json!([]))
            .unwrap_err()
            .contains("成员清单为空")
    );
    assert!(tampered(|value| {
        value["xberg_inference"]["members"][0]["install_path"] = serde_json::json!("../evil");
    })
    .is_err());
    assert!(super::parse_manifest("{not json").is_err());
    assert!(super::parse_manifest("{}").is_err());
}

#[test]
fn notice_write_error_is_reported() {
    let guard = redirect_component_env();
    let manifest = load_manifest().expect("内置清单必须可解析");
    let missing_parent = guard.root.path().join("no-such-dir/THIRD_PARTY_NOTICES.md");
    assert!(write_notice(&missing_parent, &manifest).is_err());
}

#[test]
fn ensure_notice_blocked_by_file_and_validate_runtime_dir_rejects_file() {
    let guard = redirect_component_env();
    fs::write(guard.root.path().join("licenses"), b"blocking file").unwrap();
    assert!(super::ensure_document_notice().is_err());

    let file_path = guard.root.path().join("a-file");
    fs::write(&file_path, b"x").unwrap();
    let error = super::validate_runtime_dir(&file_path).unwrap_err();
    assert!(error.contains("不是目录"), "{error}");
    let missing = guard.root.path().join("no-such-dir");
    assert!(super::validate_runtime_dir(&missing).is_err());
}

#[test]
fn runtime_dir_none_without_saved_override() {
    let _guard = redirect_component_env();
    assert_eq!(super::load_saved_runtime_dir().unwrap(), None);
    let error = super::runtime_dir().unwrap_err();
    assert!(error.contains("未找到 Xberg 运行目录"), "{error}");
    assert!(super::initialize(&AtomicBool::new(false), |_| {}).is_err());
}

#[test]
fn initialize_staged_replaces_blocking_licenses_file_then_ready() {
    let guard = redirect_component_env();
    let runtime = guard.root.path().join("runtime");
    for member in load_manifest().expect("读取清单").xberg.members {
        if !jchtools_xberg::xberg_runtime::asset_for_scenario(&member.path, "document") {
            continue;
        }
        let target = runtime.join(&member.path);
        fs::create_dir_all(target.parent().expect("成员路径有父目录")).expect("创建成员目录");
        fs::write(target, b"replaced-engine").expect("预置成员");
    }
    guard.set_runtime_dir(&runtime);
    // licenses 被普通文件占用：readiness 的 notice 补写失败，初始化走
    // staging 路径，以整目录原子替换把许可目录真正就位。
    fs::write(guard.root.path().join("licenses"), b"blocking file").unwrap();
    let mut messages = Vec::new();
    super::initialize(&AtomicBool::new(false), |message| messages.push(message))
        .expect("staging 就位应成功");
    assert!(messages
        .iter()
        .any(|message| message.contains("初始化完成")));
    let notice = guard.root.path().join("licenses/THIRD_PARTY_NOTICES.md");
    assert!(notice.is_file(), "{}", notice.display());

    // 再次初始化走已就绪早退路径。
    let mut messages = Vec::new();
    super::initialize(&AtomicBool::new(false), |message| messages.push(message))
        .expect("已就绪应直接通过");
    assert_eq!(messages, vec!["转 Markdown 组件已就绪".to_string()]);
}

#[cfg(windows)]
#[test]
fn initialization_refuses_to_replace_a_held_license_location() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let guard = redirect_component_env();
    let engine = guard.root.path().join("runtime");
    for member in load_manifest().unwrap().xberg.members {
        if jchtools_xberg::xberg_runtime::asset_for_scenario(&member.path, "document") {
            let path = engine.join(member.path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"existing base asset").unwrap();
        }
    }
    guard.set_runtime_dir(&engine);
    let licenses = guard.root.path().join("licenses");
    fs::write(&licenses, b"held prior asset").unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&licenses)
        .unwrap();
    let error = super::initialize(&AtomicBool::new(false), |_| {}).unwrap_err();
    assert!(error.contains("暂存旧资产失败"), "{error}");
    assert_eq!(fs::read(&licenses).unwrap(), b"held prior asset");
    assert_eq!(super::runtime_dir().unwrap(), engine);
    drop(held);
    super::initialize(&AtomicBool::new(false), |_| {}).unwrap();
    assert!(fs::read_to_string(licenses.join("THIRD_PARTY_NOTICES.md"))
        .unwrap()
        .contains("Xberg CLI"));
}

#[test]
fn initialize_recreates_missing_asset_root() {
    let guard = redirect_component_env();
    let root = guard.root.path().to_path_buf();
    fs::remove_dir_all(&root).unwrap();
    assert!(super::initialize(&AtomicBool::new(false), |_| {}).is_err());
    assert!(root.is_dir(), "初始化应重建资产根目录");
}

#[test]
fn saved_directory_survives_notice_publication_failure() {
    let guard = redirect_component_env();
    let runtime = guard.root.path().join("engine");
    fs::create_dir(&runtime).unwrap();
    fs::write(runtime.join("xberg.exe"), b"presence only").unwrap();
    let licenses = guard.root.path().join("licenses");
    fs::create_dir(&licenses).unwrap();
    let target = licenses.join("THIRD_PARTY_NOTICES.md");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("keep"), b"external directory").unwrap();

    let error = super::save_runtime_dir(&runtime).unwrap_err();
    assert!(
        error.contains("目录已保存") && error.contains("许可证"),
        "{error}"
    );
    assert_eq!(super::load_saved_runtime_dir().unwrap(), Some(runtime));
    assert_eq!(
        fs::read(target.join("keep")).unwrap(),
        b"external directory"
    );
    assert!(!fs::read_dir(guard.root.path()).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".notice-staging-")));
}
