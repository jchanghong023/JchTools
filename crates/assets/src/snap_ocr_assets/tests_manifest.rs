use super::tests_support::sha256_bytes;

fn license() -> super::SnapLicense {
    super::SnapLicense {
        component: "测试组件".to_string(),
        license: "MIT".to_string(),
        source: "https://fixtures.invalid".to_string(),
    }
}

fn member(path: &str, install_path: &str) -> super::SnapMember {
    super::SnapMember {
        path: path.to_string(),
        install_path: install_path.to_string(),
        size_bytes: 3,
        sha256: "ab".repeat(32),
    }
}

fn asset(archive_type: &str) -> super::SnapAsset {
    super::SnapAsset {
        id: "asset-a".to_string(),
        url: "https://fixtures.invalid/a".to_string(),
        archive_type: archive_type.to_string(),
        install_path: Some("dir/a.bin".to_string()),
        size_bytes: 10,
        sha256: "cd".repeat(32),
        members: vec![],
        license: license(),
    }
}

fn pending_worker() -> super::SnapWorker {
    super::SnapWorker {
        id: "snap-ocr-worker".to_string(),
        status: "pending-build".to_string(),
        url: "https://fixtures.invalid/worker.exe".to_string(),
        archive_type: "file".to_string(),
        install_path: "worker/v0.1.2/snap-ocr-worker.exe".to_string(),
        size_bytes: 0,
        sha256: "PENDING-BUILD".to_string(),
        members: vec![],
        license: license(),
    }
}

fn valid_manifest() -> super::SnapAssetManifest {
    super::SnapAssetManifest {
        schema_version: 1,
        assets: vec![asset("file")],
        workers: vec![pending_worker()],
        xberg_inference: None,
    }
}

fn assert_invalid(mutate: impl FnOnce(&mut super::SnapAssetManifest), expected: &str) {
    let mut manifest = valid_manifest();
    mutate(&mut manifest);
    let error = super::validate_manifest(manifest)
        .expect_err("变异后的清单必须被拒绝")
        .to_string();
    assert!(
        error.contains(expected),
        "错误应包含「{expected}」：{error}"
    );
}

#[test]
fn validate_manifest_accepts_pending_and_filled_worker_forms() {
    super::validate_manifest(valid_manifest()).expect("构建期占位形态合法");

    let mut filled = valid_manifest();
    let worker = &mut filled.workers[0];
    worker.status = "ok".to_string();
    worker.size_bytes = 42;
    worker.sha256 = sha256_bytes(b"worker");
    super::validate_manifest(filled).expect("回填完成的 worker 形态合法");
}

#[test]
fn validate_manifest_rejects_schema_and_worker_cardinality() {
    assert_invalid(|m| m.schema_version = 2, "不支持的资产清单版本");
    assert_invalid(|m| m.workers.clear(), "必须且只能有一个条目");
    assert_invalid(|m| m.workers.push(pending_worker()), "必须且只能有一个条目");
}

#[test]
fn validate_manifest_rejects_incomplete_assets_and_members() {
    assert_invalid(|m| m.assets[0].id.clear(), "清单不完整");
    assert_invalid(|m| m.assets[0].url.clear(), "清单不完整");
    assert_invalid(|m| m.assets[0].size_bytes = 0, "清单不完整");
    assert_invalid(|m| m.assets[0].sha256 = "short".to_string(), "清单不完整");
    assert_invalid(|m| m.assets[0].archive_type.clear(), "清单不完整");
    assert_invalid(
        |m| m.assets[0].install_path = Some("dir/a:b".to_string()),
        "资产路径不安全",
    );
    assert_invalid(|m| m.assets[0].install_path = None, "缺少安装路径");
    // 非 file 归档资产必须有成员清单，成员逐项校验。
    assert_invalid(
        |m| {
            m.assets[0].archive_type = "zip".to_string();
        },
        "没有成员清单",
    );
    assert_invalid(
        |m| {
            m.assets[0].archive_type = "zip".to_string();
            m.assets[0].members = vec![member("../evil.bin", "a.bin")];
        },
        "资产路径不安全",
    );
    assert_invalid(
        |m| {
            m.assets[0].archive_type = "zip".to_string();
            m.assets[0].members = vec![member("a.bin", "a:b.bin")];
        },
        "资产路径不安全",
    );
    assert_invalid(
        |m| {
            m.assets[0].archive_type = "zip".to_string();
            let mut bad = member("a.bin", "a.bin");
            bad.size_bytes = 0;
            m.assets[0].members = vec![bad];
        },
        "成员",
    );
    assert_invalid(
        |m| {
            m.assets[0].archive_type = "zip".to_string();
            let mut bad = member("a.bin", "a.bin");
            bad.sha256 = "short".to_string();
            m.assets[0].members = vec![bad];
        },
        "成员",
    );
}

#[test]
fn validate_manifest_rejects_bad_worker_entries() {
    assert_invalid(|m| m.workers[0].id.clear(), "条目不完整");
    assert_invalid(|m| m.workers[0].url.clear(), "条目不完整");
    assert_invalid(|m| m.workers[0].install_path.clear(), "条目不完整");
    // 占位条目必须保持 size=0 / sha256=PENDING-BUILD。
    assert_invalid(|m| m.workers[0].size_bytes = 1, "占位条目");
    assert_invalid(|m| m.workers[0].sha256 = "ab".repeat(32), "占位条目");
    // 回填形态：状态、大小、摘要、归档类型与固定安装路径逐项强制。
    assert_invalid(
        |m| {
            m.workers[0].status = "beta".to_string();
            m.workers[0].size_bytes = 1;
            m.workers[0].sha256 = "ab".repeat(32);
        },
        "状态无效",
    );
    assert_invalid(
        |m| {
            m.workers[0].status = "ok".to_string();
        },
        "清单不完整",
    );
    assert_invalid(
        |m| {
            m.workers[0].status = "ok".to_string();
            m.workers[0].size_bytes = 1;
            m.workers[0].sha256 = "ab".repeat(32);
            m.workers[0].archive_type = "zip".to_string();
        },
        "清单不完整",
    );
    assert_invalid(
        |m| {
            m.workers[0].status = "ok".to_string();
            m.workers[0].size_bytes = 1;
            m.workers[0].sha256 = "ab".repeat(32);
            m.workers[0].install_path = "elsewhere/worker.exe".to_string();
        },
        "安装路径必须是",
    );
}

#[test]
fn validate_manifest_rejects_bad_inference_pack_and_accepts_valid_one() {
    assert_invalid(
        |m| {
            m.xberg_inference = Some(super::SnapInferencePack {
                tag: "bad/../tag".to_string(),
                asset: asset("zip"),
            });
        },
        "tag 不合法",
    );
    assert_invalid(
        |m| {
            m.xberg_inference = Some(super::SnapInferencePack {
                tag: "v1".to_string(),
                asset: asset("file"),
            });
        },
        "必须是带成员清单的 zip 归档",
    );
    assert_invalid(
        |m| {
            m.xberg_inference = Some(super::SnapInferencePack {
                tag: "v1".to_string(),
                asset: asset("zip"),
            });
        },
        "没有成员清单",
    );
    assert_invalid(
        |m| {
            let mut pack = asset("zip");
            pack.members = vec![member("a.bin", "elsewhere/a.bin")];
            m.xberg_inference = Some(super::SnapInferencePack {
                tag: "v1".to_string(),
                asset: pack,
            });
        },
        "必须安装在 xberg-inference/v1/ 之下",
    );

    let mut manifest = valid_manifest();
    let mut pack = asset("zip");
    pack.id = "xberg-inference".to_string();
    pack.members = vec![member("a.bin", "xberg-inference/v1/a.bin")];
    manifest.xberg_inference = Some(super::SnapInferencePack {
        tag: "v1".to_string(),
        asset: pack,
    });
    super::validate_manifest(manifest).expect("合法推理组件包形态应通过");
}

#[test]
fn write_notice_covers_pending_filled_and_no_inference_forms() {
    // 内置清单形态：pending worker + 资产条目。
    let root = tempfile::tempdir().expect("创建测试目录");
    let path = root.path().join("NOTICE.md");
    super::write_notice(&path, &valid_manifest()).expect("写入 notice");
    let text = std::fs::read_to_string(&path).expect("读取 notice");
    assert!(text.contains("构建期占位（打包阶段回填）"), "{text}");
    assert!(text.contains("测试组件"), "{text}");

    let mut filled = valid_manifest();
    filled.workers[0].status = "ok".to_string();
    let path2 = root.path().join("NOTICE2.md");
    super::write_notice(&path2, &filled).expect("写入 notice");
    let text2 = std::fs::read_to_string(&path2).expect("读取 notice");
    assert!(text2.contains("状态：ok"), "{text2}");
    assert!(!text2.contains("xberg-inference/v1"), "{text2}");

    let bad_path = root.path().join("missing-dir").join("NOTICE.md");
    let error = super::write_notice(&bad_path, &valid_manifest()).expect_err("无父目录必须失败");
    assert!(error.contains("写入许可证 notice 失败"), "{error}");
}
