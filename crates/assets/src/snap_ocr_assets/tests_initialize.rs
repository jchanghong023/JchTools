use super::tests_support::{redirect_component_env, sha256_bytes};
use crate::asset_util::AssetDownloader;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

// P3-18 / O-06 / O-09：用已回填 worker 清单和有效 Xberg 成员实际初始化，
// 锁定最终返回给设置页的失败原因，而非仅检查 readiness 助手的返回值。
fn review_remediation_initialize_worker_failure(
    cached_bytes: Option<&[u8]>,
    bundled_bytes: Option<&[u8]>,
) -> (String, String) {
    let guard = redirect_component_env();
    std::env::remove_var("JCHTOOLS_TEST_BUNDLED_WORKER");
    let root = guard.root.path();
    let mut manifest = super::load_manifest().expect("解析内置清单");
    let worker = &mut manifest.workers[0];
    worker.status = "ok".into();
    worker.size_bytes = b"healthy-worker".len() as u64;
    worker.sha256 = sha256_bytes(b"healthy-worker");
    let cached_path = root.join(&worker.install_path);
    fs::create_dir_all(cached_path.parent().expect("worker 有父目录"))
        .expect("创建缓存 worker 目录");
    let missing_reason = fs::metadata(&cached_path)
        .expect_err("新建隔离目录中 worker 尚不存在")
        .to_string();
    if let Some(bytes) = cached_bytes {
        fs::write(&cached_path, bytes).expect("预置缓存 worker");
    }
    if let Some(bytes) = bundled_bytes {
        // 随包损坏用例始终带一份有效缓存，防止修复错误地回退到缓存副本。
        super::worker_ready(worker, root).expect("随包损坏场景的缓存 worker 必须完好");
        let bundled_path = root.join("bundle").join("snap-ocr-worker.exe");
        fs::create_dir_all(bundled_path.parent().expect("随包 worker 有父目录"))
            .expect("创建随包目录");
        fs::write(&bundled_path, bytes).expect("预置随包 worker");
        std::env::set_var("JCHTOOLS_TEST_BUNDLED_WORKER", &bundled_path);
    }

    let component = root.join("component");
    let shared: serde_json::Value =
        serde_json::from_str(include_str!("../../../../resources/markdown-assets.json"))
            .expect("共享清单必须可解析");
    for member in shared["xberg"]["members"].as_array().expect("共享成员清单") {
        let relative = member["path"].as_str().expect("成员相对路径");
        if jchtools_xberg::xberg_runtime::asset_for_scenario(relative, "snapshot") {
            let target = component.join(relative);
            fs::create_dir_all(target.parent().expect("组件成员有父目录")).expect("创建组件目录");
            fs::write(target, b"local-component").expect("预置有效的本地组件成员");
        }
    }
    super::snapshot_readiness(&component).expect("Xberg 前置条件必须就绪");
    let staging = root.join(".staging-review-remediation-worker");
    fs::create_dir_all(&staging).expect("创建初始化暂存目录");
    let error = super::initialize_staged_at_component(
        &manifest,
        &AtomicBool::new(false),
        &mut |_| {},
        &staging,
        root,
        &component,
        &mut no_download(),
    )
    .expect_err("缺失或损坏 worker 的实际初始化必须失败，不得回退其他副本");
    assert!(
        error.contains("重新安装当前版本的秒启工具箱"),
        "初始化失败必须保留重装指引：{error}"
    );
    (error, missing_reason)
}

// P3-18：缺失错误必须保留文件系统的具体原因，不能只剩通用修复文案。
#[test]
fn review_remediation_initialize_reports_missing_worker_reason() {
    let (error, missing_reason) = review_remediation_initialize_worker_failure(None, None);
    assert!(
        error.contains(&missing_reason),
        "初始化必须保留缺失 worker 的具体原因：{error}"
    );
}

// P3-18：大小错误与缺失、摘要错误必须可区分。
#[test]
fn review_remediation_initialize_reports_worker_size_mismatch() {
    let (error, _) = review_remediation_initialize_worker_failure(Some(b"short"), None);
    assert!(
        error.contains("大小 5，预期 14"),
        "初始化必须说明 worker 的实际大小与预期大小：{error}"
    );
}

// P3-18：等长损坏必须落到摘要原因，而不是大小错误或通用文案。
#[test]
fn review_remediation_initialize_reports_worker_digest_mismatch() {
    let (error, _) = review_remediation_initialize_worker_failure(Some(b"healthy-workXr"), None);
    assert!(
        error.contains("SHA256") && error.contains("预期"),
        "初始化必须说明 worker 摘要不匹配：{error}"
    );
}

// P3-18 / O-09：随包 worker 大小错误不得被有效缓存掩盖。
#[test]
fn review_remediation_initialize_reports_bundled_worker_size_without_fallback() {
    let (error, _) =
        review_remediation_initialize_worker_failure(Some(b"healthy-worker"), Some(b"short"));
    assert!(
        error.contains("大小 5，预期 14"),
        "随包 worker 损坏必须保留大小原因，不能回退缓存：{error}"
    );
}

// P3-18 / O-09：随包 worker 等长损坏也不得回退有效缓存。
#[test]
fn review_remediation_initialize_reports_bundled_worker_digest_without_fallback() {
    let (error, _) = review_remediation_initialize_worker_failure(
        Some(b"healthy-worker"),
        Some(b"healthy-workXr"),
    );
    assert!(
        error.contains("SHA256") && error.contains("预期"),
        "随包 worker 损坏必须保留摘要原因，不能回退缓存：{error}"
    );
}

// 覆盖 O-06：worker 校验后的取消不得提交许可证目录或替换已有 notice。
#[test]
fn initialize_cancellation_before_notice_install_preserves_existing_notice() {
    let guard = redirect_component_env();
    std::env::remove_var("JCHTOOLS_TEST_BUNDLED_WORKER");
    let root = guard.root.path();
    let mut manifest = super::load_manifest().expect("解析内置清单");
    let worker = &mut manifest.workers[0];
    let bytes = b"test-worker";
    worker.status = "ok".into();
    worker.size_bytes = bytes.len() as u64;
    worker.sha256 = sha256_bytes(bytes);
    let worker_path = root.join(&worker.install_path);
    fs::create_dir_all(worker_path.parent().expect("worker 有父目录"))
        .expect("创建缓存 worker 目录");
    fs::write(worker_path, bytes).expect("预置可校验的 worker");

    let component = root.join("component");
    let shared: serde_json::Value =
        serde_json::from_str(include_str!("../../../../resources/markdown-assets.json"))
            .expect("共享清单必须可解析");
    for member in shared["xberg"]["members"].as_array().expect("共享成员清单") {
        let relative = member["path"].as_str().expect("成员相对路径");
        if jchtools_xberg::xberg_runtime::asset_for_scenario(relative, "snapshot") {
            let target = component.join(relative);
            fs::create_dir_all(target.parent().expect("组件成员有父目录")).expect("创建组件目录");
            fs::write(target, b"local-component").expect("预置本地组件成员");
        }
    }
    let licenses = root.join("licenses");
    fs::create_dir_all(&licenses).expect("创建原有许可证目录");
    let notice = licenses.join("THIRD_PARTY_NOTICES.md");
    fs::write(&notice, b"existing-notice").expect("预置原有 notice");
    let staging = root.join(".staging-cancel-notice");
    fs::create_dir_all(&staging).expect("创建本轮暂存目录");
    let cancel = AtomicBool::new(false);
    let result = super::initialize_staged_at_component(
        &manifest,
        &cancel,
        &mut |message| {
            if message == "复用已校验的工作进程" {
                cancel.store(true, std::sync::atomic::Ordering::Release);
            }
        },
        &staging,
        root,
        &component,
        &mut no_download(),
    );
    let error = result.expect_err("提交 notice 前取消必须返回取消");
    assert!(error.contains("取消"), "{error}");
    assert_eq!(
        fs::read(notice).expect("读取原有 notice"),
        b"existing-notice"
    );
}

// ── B-1/B-2：staging 清理降级与残留兜底清理（与 markdown 侧同口径）──

// 覆盖 B-1：staging 清理失败时，已成功的关键变更不得被误报为失败（生产
// 触发：防护软件/索引器短暂持有 staging 内文件句柄，如推理组件包
// download.zip 约 291MB 长下载后解包阶段的句柄）。注入方式：staging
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
// 收尾清理，入口不清理任何残留（download.zip 残留可达约 291MB）。
// 注入方式：cancel 预置为 true，initialize 在入口清理后即被取消返回，
// 不触网、不建新 staging，本用例只断言入口清理。
#[test]
fn initialize_cleans_stale_staging_residue_at_entry() {
    let guard = redirect_component_env();
    let root = guard.root.path();
    let residue = root.join(".staging-fake");
    fs::create_dir_all(residue.join("xberg-inference")).expect("预置残留目录");
    fs::write(
        residue.join("xberg-inference").join("download.zip"),
        b"residue",
    )
    .expect("预置残留文件");

    assert_cancelled_initialize_at(root);

    assert!(
        !residue.exists(),
        "残留 staging 目录必须在 initialize 入口被兜底清理（B-2）"
    );
}

// 覆盖 B-2：单个残留目录清理失败（如被防护软件锁定）必须跳过继续，不得
// 影响其余残留清理，也不得让初始化整体失败。注入方式：对残留内文件持有
// 无 FILE_SHARE_DELETE 的句柄，remove_dir_all 稳定失败（目录不涉及改名，
// 句柄方案可行；对照 asset_util 的目录原子替换用例）。cancel 预置为 true
// 使初始化在入口清理后立即取消，避免真实联网。
// 平台门禁原因：共享模式句柄为 Windows 独有注入；无门禁的入口清理用例
// 覆盖主路径（本项目按 P-07 仅支持 Windows，门禁不影响生产平台覆盖）。
#[cfg(windows)]
#[test]
fn initialize_skips_undeletable_stale_staging_and_continues() {
    let guard = redirect_component_env();
    let root = guard.root.path();
    let locked = root.join(".staging-locked");
    fs::create_dir_all(&locked).expect("预置被锁残留目录");
    fs::write(locked.join("inner.txt"), b"x").expect("预置锁定文件");
    let normal = root.join(".staging-normal");
    fs::create_dir_all(&normal).expect("预置普通残留目录");
    fs::write(normal.join("inner.txt"), b"x").expect("预置普通残留文件");
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(locked.join("inner.txt"))
            .expect("持有无共享删除句柄");

        assert_cancelled_initialize_at(root);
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
        vec![".staging-locked".to_string()],
        "除被锁残留外不得留下其他 .staging-* 条目"
    );
}

// 覆盖 B-2 扩展：write_expected_tag 写入失败/崩溃残留的
// xberg-inference/.expected-tag-<uuid> 临时文件必须在 initialize 入口被
// 兜底清扫——修复前入口只清 .staging-*，该残留永久滞留；.old-* 备份不在
// 清扫范围（由原子替换/prune 路径管理），必须保留。
#[test]
fn initialize_cleans_stale_expected_tag_residue_at_entry() {
    let guard = redirect_component_env();
    let root = guard.root.path();
    let inference = root.join("xberg-inference");
    fs::create_dir_all(&inference).expect("预置推理组件根目录");
    let residue = inference.join(".expected-tag-deadbeef");
    fs::write(&residue, b"v1\n").expect("预置 expected-tag 残留临时文件");
    let keep_backup = inference.join(".old-deadbeef");
    fs::create_dir_all(&keep_backup).expect("预置旧备份残留");

    assert_cancelled_initialize_at(root);

    assert!(
        !residue.exists(),
        "残留的 .expected-tag-* 临时文件必须在 initialize 入口被兜底清理（B-2）"
    );
    assert!(
        keep_backup.exists(),
        ".old-* 备份不在初始化入口清扫范围（由原子替换路径管理），必须保留"
    );
}

// ── install_asset：文件/zip 成员下载落位（假下载器供给内存字节）──

struct FixtureDownloader {
    files: HashMap<String, Vec<u8>>,
    calls: usize,
}

fn no_download() -> FixtureDownloader {
    FixtureDownloader {
        files: HashMap::new(),
        calls: 0,
    }
}

fn assert_cancelled_initialize_at(root: &Path) {
    let result = super::initialize_with(
        &AtomicBool::new(true),
        &mut |_| {},
        || root.to_owned(),
        || panic!("取消后不得加载安装清单"),
        || Err("尚未安装".into()),
        |_| panic!("取消后不得解析共享配置"),
        &mut no_download(),
    );
    assert_eq!(result, Err("用户已取消初始化".into()));
}

impl AssetDownloader for FixtureDownloader {
    fn download(
        &mut self,
        url: &str,
        destination: &Path,
        _expected_size: u64,
        _expected_sha256: &str,
        _cancel: &AtomicBool,
        _progress: &mut dyn FnMut(String),
    ) -> Result<(), String> {
        self.calls += 1;
        let bytes = self
            .files
            .get(url)
            .ok_or_else(|| format!("无夹具字节：{url}"))?;
        fs::write(destination, bytes).map_err(|error| error.to_string())
    }
}

fn install_test_asset(
    id: &str,
    url: &str,
    archive_type: &str,
    install_path: Option<&str>,
    bytes: &[u8],
    members: Vec<super::SnapMember>,
) -> super::SnapAsset {
    super::SnapAsset {
        id: id.to_string(),
        url: url.to_string(),
        archive_type: archive_type.to_string(),
        install_path: install_path.map(str::to_string),
        size_bytes: bytes.len() as u64,
        sha256: sha256_bytes(bytes),
        members,
        license: super::SnapLicense {
            component: "测试组件".to_string(),
            license: "MIT".to_string(),
            source: "https://fixtures.invalid".to_string(),
        },
    }
}

fn zip_bytes(members: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write as _;
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        for (name, bytes) in members {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("写入 zip 成员");
            writer.write_all(bytes).expect("写入 zip 成员内容");
        }
        writer.finish().expect("完成 zip");
    }
    cursor.into_inner()
}

fn install_manifest(assets: Vec<super::SnapAsset>) -> super::SnapAssetManifest {
    let worker_bytes = b"worker-bytes";
    super::SnapAssetManifest {
        schema_version: 1,
        assets,
        workers: vec![super::SnapWorker {
            id: "snap-ocr-worker".to_string(),
            status: "ok".to_string(),
            url: "https://fixtures.invalid/worker.exe".to_string(),
            archive_type: "file".to_string(),
            install_path: "worker/v0.1.2/snap-ocr-worker.exe".to_string(),
            size_bytes: worker_bytes.len() as u64,
            sha256: sha256_bytes(worker_bytes),
            members: vec![],
            license: super::SnapLicense {
                component: "worker".to_string(),
                license: "MIT".to_string(),
                source: "https://fixtures.invalid".to_string(),
            },
        }],
        xberg_inference: None,
    }
}

#[test]
fn initialize_staged_installs_file_and_zip_assets_then_notice() {
    let guard = redirect_component_env();
    std::env::remove_var("JCHTOOLS_TEST_BUNDLED_WORKER");
    let root = guard.root.path();
    let component = root.join("component");
    super::tests_support::write_snapshot_component(&component);

    let worker_path = root.join("worker/v0.1.2/snap-ocr-worker.exe");
    fs::create_dir_all(worker_path.parent().expect("worker 父目录")).expect("创建 worker 目录");
    fs::write(&worker_path, b"worker-bytes").expect("预置 worker");

    let file_payload = b"file-payload".to_vec();
    let archive = zip_bytes(&[("a.txt", b"member-a"), ("dir/b.txt", b"member-b")]);
    // zip 第一个成员已在最终位置校验通过：安装时应跳过原子落位复用它，
    // 第二个成员缺失才经解包补齐。
    let member_a_target = root.join("pkg/a.txt");
    fs::create_dir_all(&member_a_target.parent().expect("成员父目录")).expect("创建成员目录");
    fs::write(&member_a_target, b"member-a").expect("预置已校验成员");

    let manifest = install_manifest(vec![
        install_test_asset(
            "file-asset",
            "https://fixtures.invalid/file.bin",
            "file",
            Some("data.bin"),
            &file_payload,
            vec![],
        ),
        install_test_asset(
            "zip-asset",
            "https://fixtures.invalid/pack.zip",
            "zip",
            None,
            &archive,
            vec![
                super::SnapMember {
                    path: "a.txt".to_string(),
                    install_path: "pkg/a.txt".to_string(),
                    size_bytes: b"member-a".len() as u64,
                    sha256: sha256_bytes(b"member-a"),
                },
                super::SnapMember {
                    path: "dir/b.txt".to_string(),
                    install_path: "pkg/dir/b.txt".to_string(),
                    size_bytes: b"member-b".len() as u64,
                    sha256: sha256_bytes(b"member-b"),
                },
            ],
        ),
    ]);
    let mut downloader = FixtureDownloader {
        files: HashMap::from([
            (
                "https://fixtures.invalid/file.bin".to_string(),
                file_payload.clone(),
            ),
            ("https://fixtures.invalid/pack.zip".to_string(), archive),
        ]),
        calls: 0,
    };
    let staging = root.join(".staging-install");
    fs::create_dir_all(&staging).expect("创建 staging");
    let result = super::initialize_staged_at_component(
        &manifest,
        &AtomicBool::new(false),
        &mut |_| {},
        &staging,
        root,
        &component,
        &mut downloader,
    );
    result.expect("工作进程及显式组件完整，文件、归档与许可证已落位");
    assert_eq!(downloader.calls, 2, "文件与 zip 资产各下载一次");
    assert_eq!(
        fs::read(root.join("data.bin")).expect("文件资产已落位"),
        file_payload
    );
    assert_eq!(
        fs::read(&member_a_target).expect("已校验成员保留"),
        b"member-a"
    );
    assert_eq!(
        fs::read(root.join("pkg/dir/b.txt")).expect("缺失成员已补齐"),
        b"member-b"
    );
    let notice = fs::read_to_string(root.join("licenses/THIRD_PARTY_NOTICES.md"))
        .expect("许可证 notice 应在最终 readiness 前原子落位");
    assert!(notice.contains("测试组件"), "{notice}");
}

#[test]
fn initialize_staged_rejects_unsupported_archive_type_after_download() {
    let guard = redirect_component_env();
    std::env::remove_var("JCHTOOLS_TEST_BUNDLED_WORKER");
    let root = guard.root.path();
    let payload = b"rar-payload".to_vec();
    let manifest = install_manifest(vec![install_test_asset(
        "rar-asset",
        "https://fixtures.invalid/pack.rar",
        "rar",
        None,
        &payload,
        vec![],
    )]);
    let mut downloader = FixtureDownloader {
        files: HashMap::from([("https://fixtures.invalid/pack.rar".to_string(), payload)]),
        calls: 0,
    };
    let staging = root.join(".staging-rar");
    fs::create_dir_all(&staging).expect("创建 staging");
    let error = super::initialize_staged_with(
        &manifest,
        &AtomicBool::new(false),
        &mut |_| {},
        &staging,
        root,
        &mut downloader,
        &|_| panic!("不支持的归档不得进入就绪检查"),
        &|| panic!("安装失败不得进入就绪检查"),
    )
    .expect_err("未知归档格式必须在下载校验后被拒绝");
    assert!(error.contains("不支持的资产归档格式"), "{error}");
    assert_eq!(downloader.calls, 1);
}

#[test]
fn initialize_staged_reuses_verified_assets_without_download() {
    let guard = redirect_component_env();
    std::env::remove_var("JCHTOOLS_TEST_BUNDLED_WORKER");
    let root = guard.root.path();
    let component = root.join("component");
    super::tests_support::write_snapshot_component(&component);
    let worker_path = root.join("worker/v0.1.2/snap-ocr-worker.exe");
    fs::create_dir_all(worker_path.parent().expect("worker 父目录")).expect("创建 worker 目录");
    fs::write(&worker_path, b"worker-bytes").expect("预置 worker");
    let payload = b"ready-payload".to_vec();
    fs::write(root.join("data.bin"), &payload).expect("预置已校验文件资产");
    let manifest = install_manifest(vec![install_test_asset(
        "file-asset",
        "https://fixtures.invalid/file.bin",
        "file",
        Some("data.bin"),
        &payload,
        vec![],
    )]);
    let mut downloader = FixtureDownloader {
        files: HashMap::new(),
        calls: 0,
    };
    let staging = root.join(".staging-reuse");
    fs::create_dir_all(&staging).expect("创建 staging");
    let result = super::initialize_staged_at_component(
        &manifest,
        &AtomicBool::new(false),
        &mut |_| {},
        &staging,
        root,
        &component,
        &mut downloader,
    );
    result.expect("已校验资产足以完成初始化");
    assert_eq!(downloader.calls, 0, "已校验资产不得重复下载");
}

#[test]
fn initialization_cleans_staging_after_success_and_reuses_completed_install() {
    let guard = redirect_component_env();
    std::env::remove_var("JCHTOOLS_TEST_BUNDLED_WORKER");
    let root = guard.root.path();
    let component = root.join("component");
    super::tests_support::write_snapshot_component(&component);
    let worker_path = root.join("worker/v0.1.2/snap-ocr-worker.exe");
    fs::create_dir_all(worker_path.parent().expect("worker 父目录")).expect("创建 worker 目录");
    fs::write(&worker_path, b"worker-bytes").expect("预置 worker");
    let url = "https://fixtures.invalid/file.bin";
    let payload = b"asset bytes";
    let manifest = || install_manifest(vec![install_test_asset(
        "new-file",
        url,
        "file",
        Some("data.bin"),
        payload,
        vec![],
    )]);
    let check_inference = || super::snapshot_readiness(&component);
    let check_ready = || {
        super::readiness::check_readiness_for(&manifest(), root, check_inference)
    };
    let cancel = AtomicBool::new(false);
    let mut downloader = FixtureDownloader {
        files: HashMap::from([(url.to_string(), payload.to_vec())]),
        calls: 0,
    };
    super::initialize_with(
        &cancel,
        &mut |_| {},
        || root.to_owned(),
        || Ok(manifest()),
        check_ready,
        |_| check_inference(),
        &mut downloader,
    )
    .expect("成功安装");
    assert_eq!(fs::read(root.join("data.bin")).expect("已落位"), payload);
    let notices = root.join("licenses/THIRD_PARTY_NOTICES.md");
    assert!(notices.is_file());
    assert!(fs::read_dir(root).expect("读取缓存").all(|entry| {
        !entry.expect("读取条目").file_name().to_string_lossy().starts_with(".staging-")
    }));
    super::initialize_with(
        &cancel,
        &mut |_| {},
        || root.to_owned(),
        || panic!("已就绪时不再加载安装清单"),
        check_ready,
        |_| panic!("已就绪时不进入安装"),
        &mut downloader,
    )
    .expect("就绪状态不重复下载");
    assert_eq!(downloader.calls, 1);
}

#[test]
fn initialization_removes_staging_but_keeps_notice_when_optional_asset_fails() {
    let dir = tempfile::tempdir().expect("隔离目录");
    let root = dir.path();
    fs::create_dir(root.join("licenses")).expect("预置许可证目录");
    let notice = root.join("licenses/THIRD_PARTY_NOTICES.md");
    fs::write(&notice, b"current notices").expect("现有许可证");
    let url = "https://fixtures.invalid/file.bin";
    let mut downloader = FixtureDownloader {
        files: HashMap::from([(url.to_string(), b"bad".to_vec())]),
        calls: 0,
    };
    let error = super::initialize_with(
        &AtomicBool::new(false),
        &mut |_| {},
        || root.to_owned(),
        || Ok(install_manifest(vec![install_test_asset(
            "new-file", url, "file", Some("data.bin"), b"new", vec![]
        )])),
        || Err("尚未安装".into()),
        |_| panic!("下载校验失败时未到推理检查"),
        &mut downloader,
    )
    .expect_err("忽略了暂存文件校验");
    assert!(error.contains("下载内容校验失败"), "{error}");
    assert_eq!(fs::read(&notice).expect("许可证未被替换"), b"current notices");
    assert!(!root.join("data.bin").exists());
    assert_eq!(fs::read_dir(root).expect("仅保留许可证目录").count(), 1);
}

#[test]
fn manifest_placeholders_block_readiness_and_never_publish_installation_notice() {
    use super::readiness::check_readiness_for;
    let root = tempfile::tempdir().expect("隔离目录");
    let dir = root.path();
    let component = dir.join("runtime");
    super::tests_support::write_snapshot_component(&component);
    let mut manifest = install_manifest(vec![]);
    manifest.workers[0].status = "pending-build".into();
    manifest.workers[0].size_bytes = 0;
    manifest.workers[0].sha256 = "PENDING-BUILD".into();

    let not_ready = check_readiness_for(&manifest, dir, || {
        panic!("随包工作进程尚未发布，应优先返回占位错误")
    });
    assert!(not_ready.expect_err("占位不得标记就绪").contains("尚未发布"));
    let staging = dir.join(".staging");
    let result = super::initialize_staged_at_component(
        &manifest,
        &AtomicBool::new(false),
        &mut |_| {},
        &staging,
        dir,
        &component,
        &mut no_download(),
    );
    assert!(result.expect_err("不可初始化未发布工作进程").contains("尚未发布"));
    assert!(!dir.join("licenses/THIRD_PARTY_NOTICES.md").exists());
}

#[test]
fn missing_or_corrupt_archive_member_is_not_installed() {
    let root = tempfile::tempdir().expect("隔离目录");
    let dir = root.path();
    fs::write(dir.join("model.onnx"), b"old-model").expect("预置型号");
    let url = "https://fixtures.invalid/models.zip";
    let expected = b"new-model";
    for (entry, actual) in [
        ("wrong.onnx", &expected[..]),
        ("model.onnx", &b"bad-model"[..]),
    ] {
        let archive = zip_bytes(&[(entry, actual)]);
        let manifest = install_manifest(vec![install_test_asset(
            "model-archive",
            url,
            "zip",
            None,
            &archive,
            vec![super::SnapMember {
                path: "model.onnx".into(),
                install_path: "model.onnx".into(),
                size_bytes: expected.len() as u64,
                sha256: sha256_bytes(expected),
            }],
        )]);
        let mut downloader = FixtureDownloader {
            files: HashMap::from([(url.to_owned(), archive)]),
            calls: 0,
        };
        let error = super::initialize_with(
            &AtomicBool::new(false),
            &mut |_| {},
            || dir.to_owned(),
            || Ok(manifest),
            || Err("需要更新模型".into()),
            |_| panic!("损坏的模型不进入就绪检查"),
            &mut downloader,
        )
        .expect_err("不能把归档内未通过校验的成员落位");
        assert!(error.contains("model-archive 成员 model.onnx 校验失败"), "{error}");
        assert_eq!(fs::read(dir.join("model.onnx")).expect("旧模型保留"), b"old-model");
        assert_eq!(fs::read_dir(dir).expect("仅剩原模型").count(), 1);
    }
}
