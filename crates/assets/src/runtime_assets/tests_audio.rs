use super::load_manifest;
use super::tests_support::{redirect_component_env, sha256_bytes};
use crate::asset_util::AssetDownloader;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

type AfterDownload = dyn FnMut(&Path);

struct AudioFixture {
    receipt: super::ComponentReceipt,
    archive: Vec<u8>,
    files: Vec<(String, Vec<u8>)>,
    requests: Vec<String>,
    cancel_download: bool,
    after_download: Option<Box<AfterDownload>>,
}

impl AudioFixture {
    fn new() -> Self {
        let files: Vec<(String, Vec<u8>)> = [
            ("ffmpeg/avcodec-63.dll", b"codec".as_slice()),
            ("ffmpeg/LICENSE.txt", b"audio license".as_slice()),
            ("ffmpeg/avformat-63.dll", b"format".as_slice()),
            ("ffmpeg/avutil-61.dll", b"utility".as_slice()),
            ("ffmpeg/swresample-7.dll", b"resample".as_slice()),
            ("models/vad/silero_vad.onnx", b"vad".as_slice()),
            (
                "models/sense_voice_zh_en_ja_ko_yue_2024_07_17/model.int8.onnx",
                b"voice".as_slice(),
            ),
            (
                "models/sense_voice_zh_en_ja_ko_yue_2024_07_17/tokens.txt",
                b"tokens".as_slice(),
            ),
        ]
        .into_iter()
        .map(|(path, bytes)| (path.into(), bytes.to_vec()))
        .collect::<Vec<_>>();
        let member = |path: &str, bytes: &[u8]| super::AssetFile {
            path: path.into(),
            size_bytes: bytes.len() as u64,
            sha256: sha256_bytes(bytes),
        };
        let components = ["document", "snapshot"]
            .into_iter()
            .map(|id| super::FeatureComponent {
                id: id.into(),
                archive: format!("xberg-{id}-{}.zip", super::XBERG_TARGET),
                requires: Vec::new(),
                size_bytes: 1,
                sha256: sha256_bytes(b"base zip"),
                members: vec![
                    member("xberg.exe", b"base engine"),
                    member("LICENSE", b"base license"),
                ],
            })
            .collect();
        let mut fixture = Self {
            receipt: super::ComponentReceipt {
                owner: "JchTools-bundled-xberg-v1".into(),
                tag: "v2099.1".into(),
                source: super::XBERG_LATEST_RELEASE_URL.into(),
                manifest: super::ReleaseAsset {
                    archive: super::XBERG_COMPONENT_MANIFEST.into(),
                    url: format!(
                        "https://github.com/jchanghong023/xberg/releases/download/v2099.1/{}",
                        super::XBERG_COMPONENT_MANIFEST
                    ),
                    size_bytes: 1,
                    sha256: sha256_bytes(b"manifest"),
                },
                components,
                audio_assets: super::AudioAsset {
                    component: super::FeatureComponent {
                        id: "audio-assets".into(),
                        archive: super::AUDIO_ARCHIVE.into(),
                        requires: Vec::new(),
                        size_bytes: 1,
                        sha256: String::new(),
                        members: files
                            .iter()
                            .map(|(path, bytes)| member(path, bytes))
                            .collect(),
                    },
                    url: format!(
                        "https://github.com/jchanghong023/xberg/releases/download/v2099.1/{}",
                        super::AUDIO_ARCHIVE
                    ),
                },
            },
            archive: Vec::new(),
            files,
            requests: Vec::new(),
            cancel_download: false,
            after_download: None,
        };
        fixture.rebuild_archive();
        fixture
    }

    fn rebuild_archive(&mut self) {
        use std::io::{Cursor, Write};
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (path, bytes) in &self.files {
            zip.start_file(
                format!("{}/{path}", super::XBERG_ARCHIVE_PREFIX),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(bytes).unwrap();
        }
        self.archive = zip.finish().unwrap().into_inner();
        self.receipt.audio_assets.component.size_bytes = self.archive.len() as u64;
        self.receipt.audio_assets.component.sha256 = sha256_bytes(&self.archive);
    }

    fn prepare(&self, root: &Path) {
        fs::create_dir_all(root).unwrap();
        for component in &self.receipt.components {
            for member in &component.members {
                let path = root.join(&member.path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(
                    path,
                    if member.path == "xberg.exe" {
                        b"base engine".as_slice()
                    } else {
                        b"base license".as_slice()
                    },
                )
                .unwrap();
            }
        }
        self.write_receipt(root);
    }

    fn write_receipt(&self, root: &Path) {
        fs::write(
            root.join(super::XBERG_RELEASE_RECEIPT),
            serde_json::to_vec(&self.receipt).unwrap(),
        )
        .unwrap();
    }

    fn install(&mut self) -> Result<PathBuf, String> {
        super::download_audio_runtime_with_downloader(&AtomicBool::new(false), |_| {}, self)
    }

    fn write_audio(&self, root: &Path) {
        for (relative, bytes) in &self.files {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
    }

    fn prepare_migration_base(&self, root: &Path) {
        self.prepare(root);
        for member in load_manifest().unwrap().xberg.members {
            if super::optional_audio_path(&member.path) {
                continue;
            }
            let path = root.join(&member.path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if !path.exists() {
                fs::write(path, b"base").unwrap();
            }
        }
        for relative in [
            "models/snapshot-ocr/det.onnx",
            "models/snapshot-ocr/rec.onnx",
            "models/snapshot-ocr/dict/dict.txt",
        ] {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"snapshot").unwrap();
        }
    }
}

impl AssetDownloader for AudioFixture {
    fn download(
        &mut self,
        url: &str,
        destination: &Path,
        _: u64,
        _: &str,
        cancel: &AtomicBool,
        _: &mut dyn FnMut(String),
    ) -> Result<(), String> {
        self.requests.push(url.into());
        fs::write(destination, &self.archive).map_err(|error| format!("夹具写入失败：{error}"))?;
        if let Some(after_download) = &mut self.after_download {
            after_download(destination);
        }
        if self.cancel_download {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }
}

#[test]
fn audio_download_uses_only_receipt_pin_and_reuses_complete_install() {
    let guard = redirect_component_env();
    let root = guard.root.path().join("bundle");
    let mut fixture = AudioFixture::new();
    fixture.prepare(&root);
    let engine = root.join("xberg.exe");
    fs::write(&engine, b"user-supplied engine").unwrap();
    let codec = root.join("ffmpeg/avcodec-63.dll");
    fs::create_dir(codec.parent().unwrap()).unwrap();
    fs::write(&codec, b"codec").unwrap();
    let alias = guard.root.path().join("existing-codec-alias.dll");
    fs::hard_link(&codec, &alias).unwrap();

    guard.set_runtime_dir(&root);
    let original = super::runtime_dir().unwrap();
    assert_eq!(fixture.install().unwrap(), original);
    assert_eq!(fixture.requests, [fixture.receipt.audio_assets.url.clone()]);
    assert_eq!(fs::read(engine).unwrap(), b"user-supplied engine");
    fixture.install().unwrap();
    assert_eq!(fixture.requests.len(), 1, "完整音频资产不得重复联网");
    let mut local_progress = Vec::new();
    assert_eq!(
        super::download_audio_runtime(&std::sync::Arc::new(AtomicBool::new(false)), |message| local_progress.push(message))
            .unwrap(),
        original
    );
    assert!(local_progress.iter().any(|message| message.contains("无需下载")));
    assert_eq!(super::runtime_dir().unwrap(), original);
    super::verify_component(
        &root,
        &fixture.receipt.audio_assets.component,
        &AtomicBool::new(false),
    )
    .unwrap();
    // 同样的字节覆盖也不算复用：已有效成员应仍是原文件。
    fs::write(alias, b"original file still linked").unwrap();
    assert_eq!(fs::read(codec).unwrap(), b"original file still linked");
}

#[test]
fn audio_integrity_cancel_and_hostile_archives_preserve_existing_files() {
    let guard = redirect_component_env();
    for failure in [
        "digest",
        "size",
        "cancel",
        "traversal",
        "base_overwrite",
        "extra",
        "member_digest",
        "missing",
    ] {
        let root = guard.root.path().join(failure);
        let mut fixture = AudioFixture::new();
        fixture.prepare(&root);
        fs::create_dir_all(root.join("ffmpeg")).unwrap();
        fs::write(root.join("ffmpeg/LICENSE.txt"), b"audio license").unwrap();
        fs::write(root.join("ffmpeg/avcodec-63.dll"), b"old incomplete codec").unwrap();
        guard.set_runtime_dir(&root);
        let original = super::runtime_dir().unwrap();
        match failure {
            "digest" => fixture.archive[0] ^= 1,
            "size" => {
                fixture.archive.pop();
            }
            "cancel" => fixture.cancel_download = true,
            "traversal" => fixture.files.push(("../escape".into(), b"bad".to_vec())),
            "base_overwrite" => fixture.files.push(("xberg.exe".into(), b"bad".to_vec())),
            "extra" => fixture
                .files
                .push(("ffmpeg/unlisted.dll".into(), b"bad".to_vec())),
            "member_digest" => fixture.files[0].1 = b"bad".to_vec(),
            "missing" => {
                fixture.files.pop();
            }
            _ => unreachable!(),
        }
        if !matches!(failure, "digest" | "size" | "cancel") {
            fixture.rebuild_archive();
            fixture.write_receipt(&root);
        }
        assert!(fixture.install().is_err(), "{failure}");
        assert_eq!(
            fs::read(root.join("xberg.exe")).unwrap(),
            b"base engine",
            "{failure}"
        );
        assert_eq!(
            fs::read(root.join("ffmpeg/LICENSE.txt")).unwrap(),
            b"audio license",
            "{failure}"
        );
        assert_eq!(
            fs::read(root.join("ffmpeg/avcodec-63.dll")).unwrap(),
            b"old incomplete codec",
            "{failure}"
        );
        assert_eq!(super::runtime_dir().unwrap(), original);
    }
}

#[test]
fn audio_receipt_rejects_unpinned_urls_and_base_member_aliases_before_network() {
    let guard = redirect_component_env();
    for path in [
        "../xberg.exe",
        "xberg.exe",
        "sherpa-onnx/onnxruntime.dll",
        "ffmpeg/../xberg.exe",
        "ffmpeg/CON.dll",
        "ffmpeg/file.dll.",
        "ffmpeg/file:ads",
    ] {
        let root = guard.root.path().join(uuid::Uuid::new_v4().to_string());
        let mut fixture = AudioFixture::new();
        fixture.prepare(&root);
        fixture.receipt.audio_assets.component.members[0].path = path.into();
        fixture.write_receipt(&root);
        guard.set_runtime_dir(&root);
        assert!(fixture.install().is_err(), "{path}");
        assert!(fixture.requests.is_empty());
        assert_eq!(fs::read(root.join("xberg.exe")).unwrap(), b"base engine");
    }
    let root = guard.root.path().join("wrong-release");
    let mut fixture = AudioFixture::new();
    fixture.prepare(&root);
    fixture.receipt.audio_assets.url = fixture
        .receipt
        .audio_assets
        .url
        .replace("v2099.1", "latest");
    fixture.write_receipt(&root);
    guard.set_runtime_dir(&root);
    assert!(fixture.install().is_err());
    assert!(fixture.requests.is_empty());
}

#[test]
fn audio_member_commit_failure_restores_invalid_and_keeps_valid_members() {
    let guard = redirect_component_env();
    let root = guard.root.path().join("target");
    let source = guard.root.path().join("source");
    let staging = guard.root.path().join("staging");
    let fixture = AudioFixture::new();
    fixture.prepare(&root);
    fixture.write_audio(&source);
    fs::create_dir(&staging).unwrap();
    fs::create_dir_all(root.join("ffmpeg")).unwrap();
    fs::write(root.join("ffmpeg/avcodec-63.dll"), b"old bytes").unwrap();
    fs::write(root.join("ffmpeg/LICENSE.txt"), b"audio license").unwrap();
    let error = super::install_audio_members(
        &root,
        &source,
        &fixture.receipt.audio_assets.component.members,
        &mut super::audio::AudioStaging::new(&staging),
        &AtomicBool::new(false),
        || Err("配置提交失败".into()),
    )
    .unwrap_err();
    assert_eq!(error, "配置提交失败");
    assert_eq!(
        fs::read(root.join("ffmpeg/avcodec-63.dll")).unwrap(),
        b"old bytes"
    );
    assert_eq!(
        fs::read(root.join("ffmpeg/LICENSE.txt")).unwrap(),
        b"audio license"
    );
    assert!(!root.join("models/vad/silero_vad.onnx").exists());
    assert_eq!(
        fs::read(source.join("ffmpeg/avcodec-63.dll")).unwrap(),
        b"codec"
    );
}

#[test]
fn unsaved_migration_warning_keeps_old_source_and_reports_warning() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.prepare_migration_base(&bundle);
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    guard.set_migration_warning("旧配置迁入尚未保存，继续使用原有效目录");
    let mut progress = Vec::new();
    let root = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| progress.push(message),
        |_, _| panic!("旧文本迁入尚未保存，不能激活新来源"),
    )
    .unwrap();
    assert_eq!(root, old);
    assert!(progress.iter().any(|message| message.contains("尚未保存")));
    assert_eq!(super::runtime_dir().unwrap(), old);
}

#[test]
fn migration_warning_without_previous_dir_errors() {
    let guard = redirect_component_env();
    guard.set_migration_warning("旧配置迁入尚未保存");
    let error = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |_, _| panic!("有迁移警告时不能激活新来源"),
    )
    .unwrap_err();
    assert!(error.contains("没有可继续使用"), "{error}");
}

#[test]
fn reinstalled_bundle_reuses_retained_audio_without_old_engine() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("uninstalled");
    let bundle = guard.root.path().join("replacement");
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    fs::write(old.join("private.txt"), b"not an asset").unwrap();
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let mut activated = false;
    let current = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |root, preserve_media| {
            assert!(!preserve_media, "旧引擎不存在，不可当作在用引擎");
            assert_eq!(fs::read(root.join("ffmpeg/avcodec-63.dll")).unwrap(), b"codec");
            activated = true;
            Ok(())
        },
    )
    .unwrap();
    assert!(activated);
    assert_eq!(current, bundle.canonicalize().unwrap());
    assert!(!current.join("private.txt").exists());
    assert_eq!(fs::read(old.join("private.txt")).unwrap(), b"not an asset");
}

#[test]
fn unreadable_partial_source_keeps_old_directory_and_allows_later_retry() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("partial");
    let bundle = guard.root.path().join("replacement");
    fixture.prepare_migration_base(&old);
    fixture.prepare_migration_base(&bundle);
    let member = old.join("ffmpeg/avcodec-63.dll");
    fs::create_dir_all(&member).unwrap();
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let mut messages = Vec::new();
    let active = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| messages.push(message),
        |_, _| panic!("无法核对原资产时不能提交"),
    )
    .unwrap();
    assert_eq!(active, old);
    assert!(messages.iter().any(|message| message.contains("无法核对") && message.contains("avcodec-63.dll")));
    assert!(!bundle.join("ffmpeg/avcodec-63.dll").exists());

    fs::remove_dir(&member).unwrap();
    fs::write(&member, b"codec").unwrap();
    super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(fs::read(bundle.join("ffmpeg/avcodec-63.dll")).unwrap(), b"codec");
    assert!(!bundle.join("models/vad/silero_vad.onnx").exists());
}
#[test]
fn bundled_migration_copies_only_compatible_members_and_preserves_source() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    jchtools_xberg::xberg_runtime::validate_assets(&old, "media").unwrap();
    fixture.prepare_migration_base(&bundle);
    fs::write(old.join("unrelated-private.bin"), b"never copy").unwrap();
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |root, preserve_media| {
            assert!(preserve_media);
            {
                std::env::set_var(super::runtime::TEST_RUNTIME_DIR_ENV, root);
                Ok(())
            }
        },
    )
    .unwrap();
    assert_eq!(result, fs::canonicalize(&bundle).unwrap());
    assert_eq!(super::runtime_dir().unwrap(), result);
    super::verify_component(
        &bundle,
        &fixture.receipt.audio_assets.component,
        &AtomicBool::new(false),
    )
    .unwrap();
    super::verify_component(
        &old,
        &fixture.receipt.audio_assets.component,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(!bundle.join("unrelated-private.bin").exists());
    assert_eq!(fs::read(bundle.join("xberg.exe")).unwrap(), b"base engine");
}

#[test]
fn occupied_engine_keeps_previous_selection_until_partial_media_can_move() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.prepare_migration_base(&bundle);
    let audio = "ffmpeg/avcodec-63.dll";
    fs::create_dir_all(old.join("ffmpeg")).unwrap();
    fs::write(old.join(audio), b"codec").unwrap();
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);

    let mut messages = Vec::new();
    let still_active = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| messages.push(message),
        |candidate, preserve_media| {
            assert!(!preserve_media);
            assert_eq!(fs::read(candidate.join(audio)).unwrap(), b"codec");
            assert_eq!(super::runtime_dir().unwrap(), old);
            Err("引擎仍有在途任务".into())
        },
    ).unwrap();
    assert_eq!(still_active, old);
    assert_eq!(super::runtime_dir().unwrap(), old);
    assert!(!bundle.join(audio).exists());
    assert!(messages.iter().any(|message| message.contains("在途任务")));

    let active = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |candidate, preserve_media| {
            assert!(!preserve_media);
            guard.set_runtime_dir(candidate);
            Ok(())
        },
    ).unwrap();
    assert_eq!(active, fs::canonicalize(&bundle).unwrap());
    assert_eq!(super::runtime_dir().unwrap(), active);
    assert_eq!(fs::read(active.join(audio)).unwrap(), b"codec");
    assert_eq!(fs::read(old.join(audio)).unwrap(), b"codec");
    assert!(!active.join("ffmpeg/avformat-63.dll").exists());
    jchtools_xberg::xberg_runtime::validate_assets(&active, "snapshot").unwrap();
    jchtools_xberg::xberg_runtime::validate_assets(&active, "document").unwrap();
}

#[test]
fn bundled_migration_commit_or_cancel_failure_keeps_old_configuration_and_audio() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    jchtools_xberg::xberg_runtime::validate_assets(&old, "media").unwrap();
    fixture.prepare_migration_base(&bundle);
    guard.set_runtime_dir(&old);
    let original = super::runtime_dir().unwrap();
    guard.set_bundled_dir(&bundle);
    let mut diagnostics = Vec::new();
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| diagnostics.push(message),
        |_root, preserve_media| {
            assert!(preserve_media);
            Err("injected failure".to_string())
        },
    )
    .unwrap();
    assert_eq!(result, original);
    assert_eq!(super::runtime_dir().unwrap(), original);
    assert!(diagnostics
        .iter()
        .any(|message| message.contains("继续使用原运行目录")));
    assert!(!bundle.join("ffmpeg/avcodec-63.dll").exists());
    super::verify_component(
        &old,
        &fixture.receipt.audio_assets.component,
        &AtomicBool::new(false),
    )
    .unwrap();
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(true),
        |_| {},
        |_, _| panic!("取消不能切源"),
    )
    .unwrap();
    assert_eq!(result, original);
}

#[test]
fn bundled_migration_retains_ready_old_media_until_target_is_compatible() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    fs::write(
        old.join("ffmpeg/avcodec-63.dll"),
        b"incompatible but present",
    )
    .unwrap();
    jchtools_xberg::xberg_runtime::validate_assets(&old, "media").unwrap();
    guard.set_runtime_dir(&old);
    let original = super::runtime_dir().unwrap();
    guard.set_bundled_dir(&bundle);
    let mut called = false;
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |_, _| {
            called = true;
            Ok(())
        },
    )
    .unwrap();
    assert!(!called, "已就绪旧媒体不兼容时不能切源");
    assert_eq!(result, original);
    assert_eq!(super::runtime_dir().unwrap(), original);
    assert!(!bundle.join("ffmpeg").exists());
    assert_eq!(
        fs::read(old.join("ffmpeg/avcodec-63.dll")).unwrap(),
        b"incompatible but present"
    );
    fixture.write_audio(&bundle);
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |root, preserve_media| {
            assert!(preserve_media);
            {
                std::env::set_var(super::runtime::TEST_RUNTIME_DIR_ENV, root);
                Ok(())
            }
        },
    )
    .unwrap();
    assert_eq!(result, fs::canonicalize(&bundle).unwrap());
    jchtools_xberg::xberg_runtime::validate_assets(&result, "media").unwrap();
    assert_eq!(
        fs::read(old.join("ffmpeg/avcodec-63.dll")).unwrap(),
        b"incompatible but present"
    );
}

#[test]
fn bundled_default_closes_notice_readiness_without_manual_initialization() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&bundle);
    guard.set_bundled_dir(&bundle);
    assert!(!guard
        .root
        .path()
        .join("licenses/THIRD_PARTY_NOTICES.md")
        .exists());
    let root = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |root, preserve_media| {
            assert!(!preserve_media);
            {
                std::env::set_var(super::runtime::TEST_RUNTIME_DIR_ENV, root);
                Ok(())
            }
        },
    )
    .unwrap();
    assert_eq!(root, fs::canonicalize(&bundle).unwrap());
    assert_eq!(
        super::runtime_dir().unwrap(),
        fs::canonicalize(&bundle).unwrap()
    );
    super::readiness().unwrap();
    assert!(guard
        .root
        .path()
        .join("licenses/THIRD_PARTY_NOTICES.md")
        .is_file());
    assert!(super::validate_media()
        .unwrap_err()
        .contains("可选音频资产"));
}

#[test]
fn audio_download_cancelled_and_receipt_missing() {
    let guard = redirect_component_env();
    let root = guard.root.path().join("bundle");
    let mut fixture = AudioFixture::new();
    fixture.prepare(&root);
    guard.set_runtime_dir(&root);
    let error =
        super::download_audio_runtime_with_downloader(&AtomicBool::new(true), |_| {}, &mut fixture)
            .unwrap_err();
    assert!(error.contains("取消"), "{error}");
    assert!(fixture.requests.is_empty());

    let bare = guard.root.path().join("bare");
    fs::create_dir_all(&bare).unwrap();
    guard.set_runtime_dir(&bare);
    let error = fixture.install().unwrap_err();
    assert!(error.contains("收据"), "{error}");
    assert!(fixture.requests.is_empty());
}

#[test]
fn audio_receipt_validation_branches_rejected_before_network() {
    let guard = redirect_component_env();
    for case in [
        "owner",
        "source",
        "manifest_archive",
        "manifest_url",
        "component_count",
        "component_duplicate",
        "component_requires",
        "component_archive",
        "base_mixed_audio",
        "audio_duplicate",
        "audio_base_path",
        "audio_bad_digest",
        "audio_reserved_filename",
        "audio_forbidden_char",
        "audio_archive",
    ] {
        let root = guard.root.path().join(case);
        let mut fixture = AudioFixture::new();
        fixture.prepare(&root);
        match case {
            "owner" => fixture.receipt.owner = "other".into(),
            "source" => fixture.receipt.source = "https://example.invalid/latest".into(),
            "manifest_archive" => fixture.receipt.manifest.archive = "wrong.zip".into(),
            "manifest_url" => fixture.receipt.manifest.url = "https://example.invalid/x".into(),
            "component_count" => {
                fixture.receipt.components.pop();
            }
            "component_duplicate" => fixture.receipt.components[1].id = "document".into(),
            "component_requires" => {
                fixture.receipt.components[0].requires = vec!["snapshot".into()];
            }
            "component_archive" => fixture.receipt.components[0].archive = "wrong.zip".into(),
            "base_mixed_audio" => {
                fixture.receipt.components[0]
                    .members
                    .push(super::AssetFile {
                        path: "ffmpeg/avcodec-63.dll".into(),
                        size_bytes: 5,
                        sha256: sha256_bytes(b"codec"),
                    });
            }
            "audio_duplicate" => {
                let duplicate = fixture.receipt.audio_assets.component.members[0].clone();
                fixture
                    .receipt
                    .audio_assets
                    .component
                    .members
                    .push(duplicate);
            }
            "audio_base_path" => {
                fixture.receipt.audio_assets.component.members[0].path = "xberg.exe".into();
            }
            "audio_bad_digest" => {
                fixture.receipt.audio_assets.component.members[0].sha256 = "short".into();
            }
            "audio_reserved_filename" => {
                fixture.receipt.audio_assets.component.members[0].path = "ffmpeg/COM1.dll".into();
            }
            "audio_forbidden_char" => {
                fixture.receipt.audio_assets.component.members[0].path = "ffmpeg/a?.dll".into();
            }
            "audio_archive" => {
                fixture.receipt.audio_assets.component.archive = "wrong.zip".into();
            }
            _ => unreachable!(),
        }
        fixture.write_receipt(&root);
        guard.set_runtime_dir(&root);
        assert!(fixture.install().is_err(), "{case}");
        assert!(fixture.requests.is_empty(), "{case}");
        assert_eq!(fs::read(root.join("xberg.exe")).unwrap(), b"base engine");
    }
}

#[test]
fn install_audio_members_rejects_non_optional_and_missing_source() {
    let guard = redirect_component_env();
    let root = guard.root.path().join("target");
    let source = guard.root.path().join("source");
    let staging = guard.root.path().join("staging");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&staging).unwrap();
    let fixture = AudioFixture::new();
    let base_member = super::AssetFile {
        path: "xberg.exe".into(),
        size_bytes: 1,
        sha256: sha256_bytes(b"x"),
    };
    let error = super::install_audio_members(
        &root,
        &source,
        std::slice::from_ref(&base_member),
        &mut super::audio::AudioStaging::new(&staging),
        &AtomicBool::new(false),
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.contains("拒绝通过音频安装覆盖基础文件"), "{error}");

    let member = fixture.receipt.audio_assets.component.members[0].clone();
    assert!(super::install_audio_members(
        &root,
        &source,
        std::slice::from_ref(&member),
        &mut super::audio::AudioStaging::new(&staging),
        &AtomicBool::new(false),
        || Ok(()),
    )
    .is_err());
    assert!(!root.join(&member.path).exists());
}

#[test]
fn pinned_audio_transport_preserves_old_media_on_failure_then_installs_verified_members() {
    let guard = redirect_component_env();
    let root = guard.root.path().join("bundle");
    let fixture = AudioFixture::new();
    fixture.prepare(&root);
    guard.set_runtime_dir(&root);
    let codec = root.join("ffmpeg/avcodec-63.dll");
    fs::create_dir(codec.parent().unwrap()).unwrap();
    fs::write(&codec, b"old codec").unwrap();
    let audio = &fixture.receipt.audio_assets;
    let cancel = AtomicBool::new(false);
    let mut states = Vec::new();
    for available in [false, true] {
        let result = super::audio::download_audio_with_transport(
            &cancel,
            |message| states.push(message),
            &mut |url, target, size, digest, cancel, progress| {
                assert_eq!(url, audio.url);
                assert_eq!(size, audio.component.size_bytes);
                assert_eq!(digest, audio.component.sha256);
                assert!(!cancel.load(std::sync::atomic::Ordering::Acquire));
                if !available {
                    fs::write(target, b"partial connection body").unwrap();
                    return Err("fixture interrupted transfer".to_string());
                }
                progress("fixture completed transfer".into());
                fs::write(target, &fixture.archive).map_err(|error| error.to_string())
            },
        );
        if available {
            assert_eq!(result.unwrap(), root);
            assert_eq!(fs::read(&codec).unwrap(), b"codec");
        } else {
            assert_eq!(result.unwrap_err(), "fixture interrupted transfer");
            assert_eq!(fs::read(&codec).unwrap(), b"old codec");
            assert!(!root.join("models/vad/silero_vad.onnx").exists());
        }
        assert_eq!(super::runtime_dir().unwrap(), root);
    }
    assert!(states.iter().any(|message| message == "fixture completed transfer"));
    super::verify_component(&root, &audio.component, &cancel).unwrap();
}

#[test]
fn unable_to_prepare_extraction_does_not_publish_audio_and_allows_retry() {
    let guard = redirect_component_env();
    let root = guard.root.path().join("bundle");
    let mut fixture = AudioFixture::new();
    fixture.prepare(&root);
    guard.set_runtime_dir(&root);
    fixture.after_download = Some(Box::new(|archive| {
        fs::write(archive.with_file_name("extracted"), b"conflicting file").unwrap();
    }));
    let error = fixture.install().unwrap_err();
    assert!(error.contains("创建音频解包目录失败"), "{error}");
    assert!(!root.join("ffmpeg").exists());
    assert!(!fs::read_dir(&root).unwrap().any(|entry| entry.unwrap().file_name()
        .to_string_lossy().starts_with(".audio-staging-")));
    fixture.after_download = None;
    assert_eq!(fixture.install().unwrap(), root);
    assert_eq!(fs::read(root.join("ffmpeg/avcodec-63.dll")).unwrap(), b"codec");
}

#[test]
fn audio_staging_cleanup_failure_preserves_verified_install_and_warns() {
    let guard = redirect_component_env();
    let root = guard.root.path().join("bundle");
    let mut fixture = AudioFixture::new();
    fixture.prepare(&root);
    guard.set_runtime_dir(&root);
    let cancel = AtomicBool::new(false);
    let mut diagnostics = Vec::new();
    let mut removed = None;
    let installed = super::audio::download_audio_runtime_with_cleanup(
        &cancel,
        |message| diagnostics.push(message),
        &mut fixture,
        |staging| {
            removed = Some(staging.to_path_buf());
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected staging cleanup failure",
            ))
        },
    )
    .unwrap();
    assert_eq!(installed, root);
    let staging = removed.expect("staging cleanup must be attempted");
    assert!(staging.file_name().unwrap().to_string_lossy().starts_with(".audio-staging-"));
    assert!(staging.is_dir(), "failed cleanup must leave ownership for retry");
    assert!(
        diagnostics.iter().any(|message| {
            message == "警告：音频暂存目录清理失败：injected staging cleanup failure"
        }),
        "{diagnostics:?}"
    );
    super::verify_component(&root, &fixture.receipt.audio_assets.component, &cancel).unwrap();
    fixture.install().unwrap();
    assert_eq!(fixture.requests.len(), 1, "清理警告不能促使下次重复下载");
}

#[test]
fn invalid_bundle_never_activates_and_explains_why_when_no_old_source_exists() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&bundle);
    fs::remove_file(bundle.join("xberg.exe")).unwrap();
    guard.set_bundled_dir(&bundle);
    let error = super::migrate_bundled_runtime(&AtomicBool::new(false), |_| {}).unwrap_err();
    assert!(error.contains("xberg.exe"), "{error}");
    assert!(super::load_saved_runtime_dir().unwrap().is_none());
    assert!(!bundle.join("ffmpeg").exists());
}

#[test]
fn migration_refuses_non_file_destination_without_touching_audio_or_selection() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    let occupied = bundle.join("ffmpeg/avcodec-63.dll");
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join("keep"), b"other writer").unwrap();
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let mut diagnostics = Vec::new();
    let active = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| diagnostics.push(message),
        |_, _| panic!("有冲突的音频成员不能提交"),
    ).unwrap();
    assert_eq!(active, old);
    assert_eq!(super::runtime_dir().unwrap(), old);
    assert!(diagnostics.iter().any(|message| message.contains("目标被非普通文件占用")));
    assert_eq!(fs::read(occupied.join("keep")).unwrap(), b"other writer");
    assert_eq!(fs::read(old.join("ffmpeg/avcodec-63.dll")).unwrap(), b"codec");
}

#[test]
fn migration_rechecks_base_and_rolls_back_media_when_validation_fails_before_commit() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);

    let mut diagnostics = Vec::new();
    let active = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| {
            if message.starts_with("离线迁移") {
                fs::remove_file(bundle.join("xberg.exe")).unwrap();
            }
            diagnostics.push(message);
        },
        |_, _| panic!("迁入过程中丢失基础组件不能提交"),
    ).unwrap();
    assert_eq!(active, old);
    assert_eq!(super::runtime_dir().unwrap(), old);
    assert!(diagnostics.iter().any(|message| message.contains("xberg.exe")));
    assert!(!bundle.join("ffmpeg").exists());
    assert_eq!(fs::read(old.join("ffmpeg/avcodec-63.dll")).unwrap(), b"codec");
}

#[test]
fn bundled_missing_falls_back_to_old_source() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    fixture.prepare_migration_base(&old);
    guard.set_runtime_dir(&old);
    let mut progress = Vec::new();
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| progress.push(message),
        |_, _| panic!("随包目录缺失时不能激活"),
    )
    .unwrap();
    assert_eq!(result, old);
    assert!(progress
        .iter()
        .any(|message| message.contains("继续使用原运行目录")));
}

#[test]
fn migration_previous_equals_bundled_activates_directly() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&bundle);
    let canonical = fs::canonicalize(&bundle).unwrap();
    guard.set_runtime_dir(&canonical);
    guard.set_bundled_dir(&bundle);
    let mut preserve_seen = None;
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |_root, preserve_media| {
            preserve_seen = Some(preserve_media);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(result, canonical);
    assert_eq!(preserve_seen, Some(false));
}

#[test]
fn migration_activation_reply_lost_but_committed_keeps_new_source() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |root, _preserve_media| {
            std::env::set_var(super::runtime::TEST_RUNTIME_DIR_ENV, root);
            Err("reply lost".to_string())
        },
    )
    .unwrap();
    assert_eq!(result, fs::canonicalize(&bundle).unwrap());
    super::verify_component(
        &bundle,
        &fixture.receipt.audio_assets.component,
        &AtomicBool::new(false),
    )
    .unwrap();
}

#[test]
fn migration_activation_uncertain_keeps_installed_members() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let error = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |_| {},
        |_root, _preserve_media| {
            std::env::set_var(super::runtime::TEST_RUNTIME_DIR_ENV, "relative-runtime");
            Err("confirm lost".to_string())
        },
    )
    .unwrap_err();
    assert!(error.contains("暂不可确认"), "{error}");
    assert!(bundle.join("ffmpeg/avcodec-63.dll").is_file());
    assert_eq!(fs::read(bundle.join("xberg.exe")).unwrap(), b"base engine");
}

#[test]
fn missing_recovery_marker_cannot_authorize_cleanup_of_failed_rollback() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let root = guard.root.path().join("bundle");
    let source = guard.root.path().join("source");
    fixture.prepare(&root);
    fixture.write_audio(&source);
    let target = root.join("ffmpeg/avcodec-63.dll");
    fs::create_dir(target.parent().unwrap()).unwrap();
    fs::write(&target, b"original").unwrap();
    let backup = super::audio::with_audio_staging(&root, &mut |_| {}, |staging, _| {
        let error = super::install_audio_members(
            &root,
            &source,
            &fixture.receipt.audio_assets.component.members,
            staging,
            &AtomicBool::new(false),
            || {
                fs::remove_file(&target).unwrap();
                fs::create_dir(&target).unwrap();
                Err("拒绝切换".into())
            },
        )
        .unwrap_err();
        assert!(error.contains("原文件备份保留于"));
        // 模拟清理时标记不可用，切勿用磁盘上是否还有标记判断是否可以删除。
        let path = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.join("recovery-required").is_file())
            .unwrap();
        fs::remove_file(path.join("recovery-required")).unwrap();
        Ok(path.join("backup-0"))
    })
    .unwrap();
    assert_eq!(fs::read(backup).unwrap(), b"original");
}

#[test]
fn failed_audio_rollback_keeps_replacements_and_backup_even_if_marker_write_fails() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let codec = bundle.join("ffmpeg/avcodec-63.dll");
    let license = bundle.join("ffmpeg/LICENSE.txt");
    fs::create_dir(codec.parent().unwrap()).unwrap();
    fs::write(&codec, b"original").unwrap();
    let mut diagnostics = Vec::new();
    let active = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| diagnostics.push(message),
        |_, _| {
            let staging = fs::read_dir(&bundle)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".audio-staging-")
                })
                .unwrap();
            fs::create_dir(staging.join("recovery-required")).unwrap();
            // 同内容的另一文件与原位改写的文件都不再属于本轮。
            fs::rename(&codec, bundle.join("moved-codec")).unwrap();
            fs::write(&codec, b"codec").unwrap();
            fs::write(&license, b"other license").unwrap();
            Err("拒绝切换".into())
        },
    )
    .unwrap();
    assert_eq!(active, old);
    assert_eq!(fs::read(codec).unwrap(), b"codec");
    assert_eq!(fs::read(license).unwrap(), b"other license");
    assert!(diagnostics
        .iter()
        .any(|message| message.contains("恢复标记写入失败")));
    assert!(fs::read_dir(bundle).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        path.join("recovery-required").is_dir()
            && fs::read_dir(path).unwrap().any(|item| {
                let item = item.unwrap();
                item.file_name().to_string_lossy().starts_with("backup-")
                    && fs::read(item.path()).unwrap() == b"original"
            })
    }));
}

#[test]
fn migration_rejects_changed_source_when_verifying_prepared_copy() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let active = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| {
            if message.starts_with("离线迁移") {
                fs::write(old.join("ffmpeg/avcodec-63.dll"), b"wrong").unwrap();
            }
        },
        |_, _| panic!("暂存副本摘要不匹配时不能激活"),
    )
    .unwrap();
    assert_eq!(active, old);
    assert!(!bundle.join("ffmpeg/avcodec-63.dll").exists());
}
#[test]
fn failed_audio_rollback_preserves_backup_when_target_is_occupied() {
    let guard = redirect_component_env();
    let fixture = AudioFixture::new();
    let old = guard.root.path().join("old");
    let bundle = guard.root.path().join("bundle");
    fixture.prepare_migration_base(&old);
    fixture.write_audio(&old);
    fixture.prepare_migration_base(&bundle);
    let target = bundle.join("ffmpeg/avcodec-63.dll");
    fs::create_dir(target.parent().unwrap()).unwrap();
    fs::write(&target, b"old incomplete codec").unwrap();
    guard.set_runtime_dir(&old);
    guard.set_bundled_dir(&bundle);
    let mut diagnostics = Vec::new();
    let result = super::migrate_bundled_runtime_with_activation(
        &AtomicBool::new(false),
        |message| diagnostics.push(message),
        |_, _| {
            fs::remove_file(&target).unwrap();
            fs::create_dir(&target).unwrap();
            fs::write(target.join("other"), b"outside writer").unwrap();
            Err("代理拒绝切换".into())
        },
    )
    .unwrap();
    assert_eq!(result, old);
    assert_eq!(fs::read(target.join("other")).unwrap(), b"outside writer");
    assert!(!bundle.join("models/vad/silero_vad.onnx").exists());
    assert!(diagnostics
        .iter()
        .any(|message| message.contains("原文件备份保留于")));
    let staging = fs::read_dir(&bundle)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join("recovery-required").is_file())
        .expect("rollback must retain the only recoverable copy");
    assert!(fs::read_dir(staging).unwrap().any(|entry| {
        let entry = entry.unwrap();
        entry.file_name().to_string_lossy().starts_with("backup-")
            && fs::read(entry.path()).unwrap() == b"old incomplete codec"
    }));
}
