use super::*;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

fn fixture_pack() -> (InferenceManifest, Vec<u8>) {
    let exe = b"fake-xberg-exe-bytes".to_vec();
    let dict = b"fake-snapshot-dict".to_vec();
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        writer
            .start_file("pkg/xberg.exe", zip::write::SimpleFileOptions::default())
            .expect("写入 zip 成员");
        writer.write_all(&exe).expect("写入成员字节");
        writer
            .start_file(
                "pkg/models/snapshot-ocr/dict.txt",
                zip::write::SimpleFileOptions::default(),
            )
            .expect("写入 zip 成员");
        writer.write_all(&dict).expect("写入成员字节");
        writer.finish().expect("完成 zip");
    }
    let archive = cursor.into_inner();
    let manifest = InferenceManifest {
        tag: "vtest-inference".to_string(),
        url: "https://fixtures.invalid/inference.zip".to_string(),
        size_bytes: archive.len() as u64,
        sha256: sha256_bytes(&archive),
        members: vec![
            InferenceMember {
                path: "pkg/xberg.exe".to_string(),
                install_path: "xberg.exe".to_string(),
                size_bytes: exe.len() as u64,
                sha256: sha256_bytes(&exe),
            },
            InferenceMember {
                path: "pkg/models/snapshot-ocr/dict.txt".to_string(),
                install_path: "models/snapshot-ocr/dict.txt".to_string(),
                size_bytes: dict.len() as u64,
                sha256: sha256_bytes(&dict),
            },
        ],
    };
    (manifest, archive)
}

struct FakeDownloader {
    archive: Vec<u8>,
    fail: bool,
    calls: usize,
}

impl AssetDownloader for FakeDownloader {
    fn download(
        &mut self,
        _url: &str,
        destination: &Path,
        _expected_size: u64,
        _expected_sha256: &str,
        _cancel: &AtomicBool,
        _progress: &mut dyn FnMut(String),
    ) -> Result<(), String> {
        self.calls += 1;
        if self.fail {
            return Err("模拟下载失败".to_string());
        }
        fs::write(destination, &self.archive).map_err(|error| error.to_string())
    }
}

fn run_install(
    inference: &InferenceManifest,
    root: &Path,
    downloader: &mut FakeDownloader,
) -> Result<(), String> {
    let staging = root.join("staging");
    fs::create_dir_all(&staging).expect("创建 staging");
    install_inference_pack(
        inference,
        &staging,
        root,
        &AtomicBool::new(false),
        downloader,
        &mut |_message: String| {},
    )
}

#[test]
fn install_places_members_prunes_old_tags_and_reuses_without_redownload() {
    let root = tempfile::tempdir().expect("创建测试根");
    let (manifest, archive) = fixture_pack();
    let old = root.path().join("xberg-inference/vold");
    fs::create_dir_all(&old).expect("预置旧版本目录");
    fs::write(old.join("xberg.exe"), b"old").expect("预置旧文件");
    let mut downloader = FakeDownloader {
        archive,
        fail: false,
        calls: 0,
    };
    run_install(&manifest, root.path(), &mut downloader).expect("首次安装应成功");
    let component = root.path().join("xberg-inference/vtest-inference");
    assert_eq!(
        fs::read(component.join("xberg.exe")).expect("xberg.exe 已安装"),
        b"fake-xberg-exe-bytes"
    );
    assert_eq!(
        fs::read(component.join("models/snapshot-ocr/dict.txt")).expect("字典已安装"),
        b"fake-snapshot-dict"
    );
    assert!(!old.exists(), "旧版本目录必须被移除（不混用版本）");
    inference_ready(&manifest, root.path()).expect("安装后成员级校验应通过");

    downloader.calls = 0;
    run_install(&manifest, root.path(), &mut downloader).expect("复用应成功");
    assert_eq!(downloader.calls, 0, "已校验安装不得重下");
}

#[test]
fn install_failures_keep_existing_install() {
    let root = tempfile::tempdir().expect("创建测试根");
    let (manifest, archive) = fixture_pack();
    let mut downloader = FakeDownloader {
        archive: archive.clone(),
        fail: false,
        calls: 0,
    };
    run_install(&manifest, root.path(), &mut downloader).expect("首次安装应成功");
    let component = root.path().join("xberg-inference/vtest-inference");
    fs::write(component.join("xberg.exe"), b"tampered").expect("破坏一个成员");

    // 下载器直接失败：不得触碰既有（虽已篡改）成员文件。
    let mut failing = FakeDownloader {
        archive: archive.clone(),
        fail: true,
        calls: 0,
    };
    let error = run_install(&manifest, root.path(), &mut failing).expect_err("下载失败必须失败");
    assert!(error.contains("模拟下载失败"), "{error}");
    assert_eq!(fs::read(component.join("xberg.exe")).unwrap(), b"tampered");

    // 供给坏归档：独立复核摘要失败，错误说明校验失败。
    let mut corrupt = FakeDownloader {
        archive: b"corrupt-archive".to_vec(),
        fail: false,
        calls: 0,
    };
    let error = run_install(&manifest, root.path(), &mut corrupt).expect_err("摘要不符必须失败");
    assert!(error.contains("校验失败"), "{error}");

    // 篡改成员可被 inference_ready 发现并点名。
    let error = inference_ready(&manifest, root.path()).expect_err("篡改必须被发现");
    assert!(error.contains("xberg.exe"), "{error}");
}

#[test]
fn install_cancelled_before_download_makes_no_download() {
    let root = tempfile::tempdir().expect("创建测试根");
    let (manifest, archive) = fixture_pack();
    let mut downloader = FakeDownloader {
        archive,
        fail: false,
        calls: 0,
    };
    let staging = root.path().join("staging");
    fs::create_dir_all(&staging).expect("创建 staging");
    let error = install_inference_pack(
        &manifest,
        &staging,
        root.path(),
        &AtomicBool::new(true),
        &mut downloader,
        &mut |_message: String| {},
    )
    .expect_err("预置取消必须停止");
    assert!(error.contains("取消"), "{error}");
    assert_eq!(downloader.calls, 0);
}

#[test]
fn resolve_with_tag_covers_missing_single_and_multiple_dirs() {
    let root = tempfile::tempdir().expect("创建测试根");
    let base = root.path().join("xberg-inference");
    // 不存在：missing_message 原样返回。
    assert_eq!(
        resolve_component_with_tag(&base, Some("v1"), "未配置").expect_err("缺失必须失败"),
        "未配置"
    );
    fs::create_dir_all(base.join("vinstalled")).expect("预置安装目录");
    // 单个目录但 tag 不一致：指明安装与清单要求并指引更新。
    let error =
        resolve_component_with_tag(&base, Some("vexpected"), "未配置").expect_err("不一致必须失败");
    assert!(
        error.contains("vexpected") && error.contains("更新"),
        "{error}"
    );
    assert_eq!(
        resolve_component_with_tag(&base, Some("vinstalled"), "未配置").expect("一致应解析"),
        base.join("vinstalled")
    );
    assert_eq!(
        resolve_component_with_tag(&base, None, "未配置").expect("无 tag 时唯一目录可解析"),
        base.join("vinstalled")
    );
    // 多目录：优先清单 tag；无清单要求或无 tag 时明确失败。
    fs::create_dir_all(base.join("vnew")).expect("预置新版本目录");
    assert_eq!(
        resolve_component_with_tag(&base, Some("vnew"), "未配置").expect("应选中清单 tag"),
        base.join("vnew")
    );
    let error = resolve_component_with_tag(&base, Some("vabsent"), "未配置")
        .expect_err("清单 tag 不在场必须失败");
    assert!(error.contains("vabsent"), "{error}");
    let error = resolve_component_with_tag(&base, None, "未配置")
        .expect_err("多目录无 tag 无法确定必须失败");
    assert!(error.contains("无法确定"), "{error}");
}
