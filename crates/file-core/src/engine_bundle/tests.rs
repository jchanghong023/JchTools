use super::locate::{engine_name, manifest_expectation, resolve_among};
use super::release::{existing_release_dirs, fresh_release_dir, hash_matches, write_atomic};
use super::*;
use sha2::{Digest, Sha256};
use std::path::Path;

// 覆盖 E-02：固定释放目录本身被文件占用时，使用同级独立目录，不删除占用文件。
#[test]
fn resolve_uses_sibling_release_when_fixed_directory_is_a_file() {
    if !embedded_available() {
        eprintln!("warning: 未内嵌 7-Zip，固定目录被文件占用的回归未执行");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("fixed-engine");
    std::fs::write(&base, b"user owned file").unwrap();
    let executable = resolve_among(None, Some(&base)).unwrap();
    assert_valid_executable(&executable);
    assert_eq!(
        executable.parent().unwrap().parent().unwrap(),
        root.path().join("fixed-engine-releases")
    );
    assert_eq!(std::fs::read(&base).unwrap(), b"user owned file");
    assert_eq!(
        resolve_among(None, Some(&base)).unwrap(),
        executable,
        "后续启动须复用已校验的同级独立副本"
    );
}

// 覆盖 E-02：无内嵌构建也能验证固定目录占用时的独立释放路径规划与复用发现。
#[test]
fn independent_release_preserves_fixed_directory_occupier() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("fixed-engine");
    std::fs::write(&base, b"user owned file").unwrap();
    let first = fresh_release_dir(&base).unwrap();
    let second = fresh_release_dir(&base).unwrap();
    assert_ne!(first, second);
    assert_eq!(
        first.parent().unwrap(),
        root.path().join("fixed-engine-releases")
    );
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(existing_release_dirs(&base), expected);
    assert_eq!(std::fs::read(base).unwrap(), b"user owned file");
}

/// 释放临时文件不得覆盖碰巧使用旧命名格式的既有文件。
// 覆盖 E-02
#[test]
fn write_atomic_preserves_preexisting_part_file() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join(engine_name());
    let sentinel = directory
        .path()
        .join(format!("{}.part-{}", engine_name(), std::process::id()));
    std::fs::write(&sentinel, b"user owned temporary file").unwrap();
    write_atomic(&target, b"new engine").unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"new engine");
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"user owned temporary file",
        "释放不得改写或移除既有临时文件"
    );
}

/// 候选目录中的旧命名临时文件不因名称匹配而获得删除授权。
// 覆盖 E-02
#[test]
fn resolve_preserves_unowned_part_files() {
    if !embedded_available() {
        eprintln!("warning: 未内嵌 7-Zip，引擎释放的临时文件所有权用例未执行");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let sentinel = directory
        .path()
        .join(format!("{}.part-12345", engine_name()));
    std::fs::write(&sentinel, b"user owned temporary file").unwrap();
    let executable = resolve_among(None, Some(directory.path())).unwrap();
    assert_valid_executable(&executable);
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"user owned temporary file",
        "候选解析不得按名称清理无所有权文件"
    );
}

/// 未内嵌引擎时 embedded_available 必须返回 false（合法开发配置，不是失败）；
/// 内嵌时返回 true，且与 FILES / MANIFEST 一致。
// 覆盖 E-05
#[test]
fn embedded_available_matches_build_configuration() {
    if embedded_available() {
        assert!(
            !embedded::FILES.is_empty(),
            "embedded_available 为 true 时 FILES 不得为空"
        );
        assert!(
            !embedded::MANIFEST.is_empty(),
            "embedded_available 为 true 时 MANIFEST 不得为空"
        );
    } else {
        // 未运行 fetch-7zip.ps1 或引擎不完整：合法的开发配置，但必须在测试输出里可见，
        // 避免「无内嵌时静默空转」掩盖真实回归；CI 需另有带引擎的构建路径。
        eprintln!("warning: 本构建未内嵌 7-Zip 引擎（开发配置合法）；带引擎的 CI 构建须覆盖 release 校验路径");
        assert!(
            embedded::FILES.is_empty() || embedded::MANIFEST.is_empty(),
            "embedded_available() 与 FILES/MANIFEST 状态不一致"
        );
    }
}

/// 用户把自备引擎放进释放目录后，程序不得用内嵌副本覆盖它（LGPL 可替换要求）。
// 覆盖 E-02
#[test]
fn release_never_overwrites_existing_files() {
    if !embedded_available() {
        eprintln!("warning: 未内嵌 7-Zip 引擎，跳过 release 不覆盖已有文件的测试；带引擎构建须在 CI 验证此路径");
        return;
    }
    let (name, _) = embedded::FILES
        .first()
        .copied()
        .expect("内嵌可用时至少有一个引擎文件");
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join(name);
    std::fs::write(&target, b"user supplied engine").unwrap();
    release(directory.path()).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"user supplied engine");
    std::fs::remove_file(&target).unwrap();
    release(directory.path()).unwrap();
    assert!(target.is_file(), "缺失的引擎文件应从内嵌副本释放");
}

/// 有内嵌时 release 必须写出与清单一致的文件（写入后逐文件 sha256 校验）。
// 覆盖 E-02
#[test]
fn release_writes_files_matching_manifest_hashes() {
    if !embedded_available() {
        eprintln!(
            "warning: 未内嵌 7-Zip 引擎，跳过 release 哈希校验测试；带引擎构建须在 CI 验证此路径"
        );
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    release(directory.path()).unwrap();
    let manifest: serde_json::Value =
        serde_json::from_str(embedded::MANIFEST).expect("内嵌清单应是合法 JSON");
    let entries = manifest["files"]
        .as_array()
        .expect("内嵌清单应有 files 数组");
    assert!(!entries.is_empty());
    for entry in entries {
        let name = entry["name"].as_str().expect("清单条目应有 name");
        let expected = entry["sha256"]
            .as_str()
            .expect("清单条目应有 sha256")
            .to_lowercase();
        let path = directory.path().join(name);
        assert!(path.is_file(), "内嵌引擎文件 {name} 应被释放");
        assert!(
            hash_matches(&path, &expected).unwrap(),
            "释放后的 {name} 必须与清单 sha256 一致"
        );
    }
}

/// 在临时目录里用内嵌副本释放出一份「与清单一致」的引擎目录，充当合法随包目录。
fn valid_engine_dir() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    release(directory.path()).unwrap();
    directory
}

/// 往目录里写入与清单不一致的引擎文件（主程序必写；Windows 上补一份坏 7z.dll）。
fn write_tampered_engine(directory: &Path) {
    std::fs::write(directory.join(engine_name()), b"tampered engine bytes").unwrap();
    #[cfg(windows)]
    std::fs::write(directory.join("7z.dll"), b"tampered engine bytes").unwrap();
}

/// 断言路径是引擎文件且与内嵌清单一致。
fn assert_valid_executable(path: &Path) {
    assert!(
        hash_matches(path, &manifest_expectation(engine_name()).unwrap()).unwrap(),
        "{} 应与内嵌清单 sha256 一致",
        path.display()
    );
}
fn write_external_manifest(directory: &Path, executable: &[u8], library: &[u8]) {
    let digest = |bytes: &[u8]| hex::encode(Sha256::digest(bytes));
    let manifest = serde_json::json!({
        "version": "26.03",
        "upstream": "https://www.7-zip.org/",
        "installer": {
            "name": "7z2603-x64.msi",
            "sha256": "a".repeat(64),
            "url": "https://github.com/ip7z/7zip/releases/download/26.03/7z2603-x64.msi"
        },
        "source": {
            "name": "7z2603-src.tar.xz",
            "sha256": "b".repeat(64),
            "url": "https://github.com/ip7z/7zip/releases/download/26.03/7z2603-src.tar.xz"
        },
        "files": [
            {"name": engine_name(), "sha256": digest(executable)},
            {"name": "7z.dll", "sha256": digest(library)}
        ]
    });
    std::fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
}

/// 构建未内嵌引擎时，只接受随包目录中声明并校验通过的清单。
// 覆盖 E-01 / E-02 / E-05
#[test]
fn resolve_without_embedded_validates_bundled_manifest() {
    if embedded_available() {
        return; // 仅无内嵌构建执行（该配置合法，见 embedded_available_matches_build_configuration）
    }
    let bundled = tempfile::tempdir().unwrap();
    let executable = b"external 7-Zip executable";
    let library = b"external 7-Zip library";
    std::fs::write(bundled.path().join(engine_name()), executable).unwrap();
    std::fs::write(bundled.path().join("7z.dll"), library).unwrap();
    write_external_manifest(bundled.path(), executable, library);
    let path = resolve_among(Some(bundled.path()), None).unwrap();
    assert_eq!(path, bundled.path().join(engine_name()));
    let expected = hex::encode(Sha256::digest(executable));
    assert!(
        hash_matches(&path, &expected).unwrap(),
        "通过外部清单校验的引擎应保留其声明字节"
    );

    std::fs::write(&path, b"modified executable").unwrap();
    let error = resolve_among(Some(bundled.path()), None).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("sha256 与清单不一致"),
        "与外部清单不匹配的引擎必须被拒绝：{message}"
    );
}

/// 单文件引擎不依赖 DLL；双组件引擎缺少 DLL 时须指出缺失成员。
// 覆盖 E-01 / E-02 / E-05
#[test]
fn resolve_without_embedded_reports_missing_manifest_member() {
    if embedded_available() {
        return; // 仅无内嵌构建执行
    }
    let bundled = tempfile::tempdir().unwrap();
    let executable = b"only main exe";
    std::fs::write(bundled.path().join(engine_name()), executable).unwrap();
    write_external_manifest(bundled.path(), executable, b"missing library");
    let result = resolve_among(Some(bundled.path()), None);
    if engine_name() == "7zz" {
        assert_eq!(result.unwrap(), bundled.path().join(engine_name()));
    } else {
        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains("缺少 7z.dll"),
            "报错应说明随包清单声明的 7z.dll 缺失：{message}"
        );
    }
}

/// 候选均不可用时的最终报错必须包含各候选的原因（哪份引擎、哪个文件、什么问题）。
// 覆盖 E-02 / E-05
#[test]
fn resolve_reports_per_candidate_reasons_when_all_candidates_invalid() {
    if !embedded_available() {
        eprintln!(
            "warning: 未内嵌 7-Zip 引擎，跳过全候选不可用报错测试；带引擎构建须在 CI 验证此路径"
        );
        return;
    }
    let bundled = tempfile::tempdir().unwrap();
    write_tampered_engine(bundled.path());
    // 内嵌释放基目录落在一个普通文件之下：释放必然失败，模拟「新位置也无法产出可用引擎」。
    let base = tempfile::tempdir().unwrap();
    let blocked = base.path().join("occupied.txt");
    std::fs::write(&blocked, b"occupied").unwrap();
    let embedded_base = blocked.join("engine");
    let error = resolve_among(Some(bundled.path()), Some(&embedded_base)).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("随包"),
        "报错应说明随包候选被拒：{message}"
    );
    assert!(
        message.contains(&format!("{} 的 sha256 与清单不一致", engine_name())),
        "报错应给出具体文件与不一致原因：{message}"
    );
    assert!(
        message.contains(&bundled.path().display().to_string()),
        "报错应指出是哪份随包引擎：{message}"
    );
}

/// 已释放位置存在哈希不一致的引擎文件时：不得使用、不得覆盖或删除，
/// 必须释放到新的独立自有位置，校验通过后才使用（自愈）。
// 覆盖 E-02
#[test]
fn resolve_releases_to_fresh_location_when_existing_file_hash_mismatches() {
    if !embedded_available() {
        eprintln!("warning: 未内嵌 7-Zip 引擎，跳过新位置释放测试；带引擎构建须在 CI 验证此路径");
        return;
    }
    let base = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(base.path()).unwrap();
    std::fs::write(base.path().join(engine_name()), b"corrupted engine bytes").unwrap();
    let path = resolve_among(None, Some(base.path())).unwrap();
    let released_dir = path.parent().expect("返回路径应有父目录");
    assert_eq!(
        released_dir.parent(),
        Some(base.path()),
        "新释放位置应是内嵌释放目录下的独立子目录"
    );
    assert!(
        released_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("release-")),
        "独立释放目录应以 release- 命名：{}",
        released_dir.display()
    );
    assert_valid_executable(&path);
    // 被占用的无效文件不得删除或改写。
    assert_eq!(
        std::fs::read(base.path().join(engine_name())).unwrap(),
        b"corrupted engine bytes",
        "固定释放位置的无效文件必须原样保留"
    );
}

/// 随包目录校验不可用（哈希不一致）时：拒绝该候选并回退到内嵌释放，而不是警告后照常执行。
// 覆盖 E-02
#[test]
fn resolve_falls_back_to_embedded_when_bundled_dir_hash_mismatches() {
    if !embedded_available() {
        eprintln!("warning: 未内嵌 7-Zip 引擎，跳过随包回退测试；带引擎构建须在 CI 验证此路径");
        return;
    }
    let bundled = tempfile::tempdir().unwrap();
    write_tampered_engine(bundled.path());
    let base = tempfile::tempdir().unwrap();
    let path = resolve_among(Some(bundled.path()), Some(base.path())).unwrap();
    assert_ne!(
        path.parent(),
        Some(bundled.path()),
        "不得使用与清单不一致的随包引擎"
    );
    assert_valid_executable(&path);
    assert_eq!(
        std::fs::read(bundled.path().join(engine_name())).unwrap(),
        b"tampered engine bytes",
        "随包目录里的文件必须原样保留"
    );
}

/// 随包目录缺少必需组件时回退内嵌；单文件引擎移除主程序，双组件引擎移除 DLL。
// 覆盖 E-02
#[test]
fn resolve_falls_back_when_bundled_dir_missing_dll() {
    if !embedded_available() {
        eprintln!(
            "warning: 未内嵌 7-Zip 引擎，跳过随包缺 dll 回退测试；带引擎构建须在 CI 验证此路径"
        );
        return;
    }
    let bundled = valid_engine_dir();
    let missing = if engine_name() == "7zz" {
        engine_name()
    } else {
        "7z.dll"
    };
    std::fs::remove_file(bundled.path().join(missing)).unwrap();
    let base = tempfile::tempdir().unwrap();
    let path = resolve_among(Some(bundled.path()), Some(base.path())).unwrap();
    assert_ne!(
        path.parent(),
        Some(bundled.path()),
        "不完整的随包引擎目录不得被使用"
    );
    assert_valid_executable(&path);
}

/// 合法随包目录仍然最优先，行为不变。
// 覆盖 E-02
#[test]
fn resolve_prefers_valid_bundled_dir() {
    if !embedded_available() {
        eprintln!("warning: 未内嵌 7-Zip 引擎，跳过随包优先测试；带引擎构建须在 CI 验证此路径");
        return;
    }
    let bundled = valid_engine_dir();
    let base = tempfile::tempdir().unwrap();
    let path = resolve_among(Some(bundled.path()), Some(base.path())).unwrap();
    assert_eq!(path, bundled.path().join(engine_name()));
}

/// 构建未内嵌引擎且随包目录缺少清单时：即使主程序与 7z.dll 齐备也拒绝
///（E-02：候选必须按清单逐文件校验，不存在「最小检查」旁路）。
// 覆盖 E-02 / E-05
#[test]
fn resolve_without_embedded_rejects_bundled_dir_without_manifest() {
    if embedded_available() {
        return; // 仅无内嵌构建执行（该配置合法，见 embedded_available_matches_build_configuration）
    }
    let bundled = tempfile::tempdir().unwrap();
    std::fs::write(bundled.path().join(engine_name()), b"user supplied engine").unwrap();
    #[cfg(windows)]
    std::fs::write(bundled.path().join("7z.dll"), b"user supplied engine").unwrap();
    let error = resolve_among(Some(bundled.path()), None).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("无法验证 7-Zip 清单"),
        "报错应说明随包引擎清单不可验证：{message}"
    );
}

/// 构建未内嵌引擎且随包清单声明的主程序缺失时：显式报错并说明缺失成员。
// 覆盖 E-02 / E-05
#[test]
fn resolve_without_embedded_reports_incomplete_bundled_dir() {
    if embedded_available() {
        return; // 仅无内嵌构建执行
    }
    let bundled = tempfile::tempdir().unwrap();
    let library = b"only 7z.dll";
    std::fs::write(bundled.path().join("7z.dll"), library).unwrap();
    write_external_manifest(bundled.path(), b"missing executable", library);
    let error = resolve_among(Some(bundled.path()), None).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains(&format!("缺少 {}", engine_name())),
        "报错应说明随包引擎缺少清单声明的主程序：{message}"
    );
}

#[test]
fn external_manifest_rejects_incomplete_ambiguous_or_unofficial_releases() {
    use super::locate::external_required_engine_files;
    use serde_json::{json, Value};

    let directory = tempfile::tempdir().unwrap();
    let executable = b"synthetic payload";
    let library = b"synthetic library";
    write_external_manifest(directory.path(), executable, library);
    let path = directory.path().join("manifest.json");
    let original: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut uppercase = original.clone();
    uppercase["files"][0] = json!({
        "name": engine_name().to_ascii_uppercase(),
        "sha256": hex::encode_upper(Sha256::digest(executable))
    });
    std::fs::write(&path, serde_json::to_vec(&uppercase).unwrap()).unwrap();
    let expected = (
        engine_name().to_owned(),
        hex::encode(Sha256::digest(executable)),
    );
    assert_eq!(
        external_required_engine_files(directory.path()).unwrap()[0],
        expected
    );

    let check_bad_manifest = |manifest: &Value, reason: &str| {
        std::fs::write(&path, serde_json::to_vec(manifest).unwrap()).unwrap();
        let error = external_required_engine_files(directory.path()).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
    };
    for (key, value, reason) in [
        ("version", Value::Null, "缺少 version"),
        ("version", json!("26-03"), "version 格式无效"),
        ("version", json!("2x.03"), "version 格式无效"),
        ("version", json!("26.0x"), "version 格式无效"),
        (
            "upstream",
            json!("https://mirror.invalid/"),
            "upstream 不是官方地址",
        ),
        ("installer", Value::Null, "缺少 installer 信息"),
        ("files", Value::Null, "缺少 files 数组"),
        ("files", json!([]), "缺少必需文件"),
    ] {
        let mut invalid = original.clone();
        invalid[key] = value;
        check_bad_manifest(&invalid, reason);
    }
    for kind in ["installer", "source"] {
        for (key, field) in [("name", "名称"), ("url", "URL"), ("sha256", "sha256")] {
            let mut invalid = original.clone();
            invalid[kind].as_object_mut().unwrap().remove(key).unwrap();
            check_bad_manifest(&invalid, &format!("随包引擎清单缺少 {kind} 的 {field}"));
        }
        for (key, value, reason) in [
            ("name", Value::Null, "名称"),
            ("name", json!("asset.bin"), "名称与版本不匹配"),
            (
                "url",
                json!("https://mirror.invalid/"),
                "不是对应官方 release",
            ),
            ("sha256", Value::Null, "sha256"),
            ("sha256", json!("g".repeat(64)), "sha256 格式无效"),
        ] {
            let mut invalid = original.clone();
            invalid[kind][key] = value;
            check_bad_manifest(&invalid, reason);
        }
    }
    for (hash, reason) in [
        (Value::Null, "缺少"),
        (json!("abcd"), "格式无效"),
        (json!("g".repeat(64)), "格式无效"),
    ] {
        let mut invalid = original.clone();
        invalid["files"][0]["sha256"] = hash;
        check_bad_manifest(&invalid, reason);
    }
    let mut duplicate = uppercase.clone();
    duplicate["files"]
        .as_array_mut()
        .unwrap()
        .push(original["files"][0].clone());
    check_bad_manifest(&duplicate, "重复声明");
    std::fs::write(&path, b"{").unwrap();
    assert!(external_required_engine_files(directory.path())
        .unwrap_err()
        .to_string()
        .contains("解析"));
    std::fs::remove_file(&path).unwrap();
    assert!(external_required_engine_files(directory.path())
        .unwrap_err()
        .to_string()
        .contains("读取"));
}

#[test]
fn embedded_release_refuses_unsafe_paths_corrupt_data_and_occupied_target() {
    use super::release::release_from;
    use std::io::Write as _;

    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().join("engine");
    let bytes = b"inert engine fixture";
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes).unwrap();
    let compressed = encoder.finish().unwrap();
    let name = engine_name();
    let expected = hex::encode(Sha256::digest(bytes));
    let manifest = |name: &str, hash: &str| {
        serde_json::json!({"files": [{"name": name, "sha256": hash}]}).to_string()
    };
    let bundled = manifest(name, &expected);
    let target = base.join(name);

    assert!(release_from(
        &base,
        &manifest("../outside", &expected),
        &[("../outside", &compressed)]
    )
    .unwrap_err()
    .to_string()
    .contains("文件名不安全"));
    assert!(!directory.path().join("outside").exists());
    assert!(release_from(&base, &bundled, &[])
        .unwrap_err()
        .to_string()
        .contains("缺少清单里声明"));
    assert!(
        release_from(&base, &bundled, &[(name, b"not a zlib stream")])
            .unwrap_err()
            .to_string()
            .contains("解压内嵌引擎失败")
    );
    let wrong_digest = manifest(name, &"0".repeat(64));
    assert!(release_from(&base, &wrong_digest, &[(name, &compressed)])
        .unwrap_err()
        .to_string()
        .contains("与清单不一致"));
    assert!(
        !target.exists(),
        "invalid release must not publish a target"
    );

    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("keep.txt"), b"user").unwrap();
    assert!(release_from(&base, &bundled, &[(name, &compressed)])
        .unwrap_err()
        .to_string()
        .contains("写入引擎文件失败"));
    assert_eq!(std::fs::read(target.join("keep.txt")).unwrap(), b"user");
    assert_eq!(
        std::fs::read_dir(&base).unwrap().count(),
        1,
        "failed release leaves no owned temporary file"
    );
    std::fs::remove_dir_all(&target).unwrap();
    release_from(&base, &bundled, &[(name, &compressed)]).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), bytes);
}
