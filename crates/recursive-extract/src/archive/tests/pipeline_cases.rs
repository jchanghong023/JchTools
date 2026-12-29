use super::*;

// 假引擎管线 UT：清单解析、卷头佐证、解码观察与合入全部走生产代码，
// 外部 7-Zip 子进程由进程内 FakeEngine 替代（输出行与暂存文件由脚本给定）。

fn temp_root() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    (temp, root)
}

#[test]
fn numbered_composite_unwraps_reassembled_stream_only_if_it_yields_tar() {
    for kind in ["tar", "gzip"] {
        let (temp, root) = temp_root();
        fs::write(root.join("pack.tar.gz.001"), b"part one").unwrap();
        fs::write(root.join("pack.tar.gz.002"), b"part two").unwrap();
        let (fake, engine) = fake_harness();
        fake.register(
            "pack.tar.gz.001",
            FakeArchive {
                header: ["--", "Type = split", "Volumes = 2"]
                    .map(str::to_owned)
                    .into(),
                ..fake_spec(&[("pack.tar.gz", 4)], &[("pack.tar.gz", b"gzip")])
            },
        );
        fake.register(
            "pack.tar.gz",
            FakeArchive {
                header: ["--", "Type = gzip"].map(str::to_owned).into(),
                ..fake_spec(&[("pack.tar", 3)], &[("pack.tar", b"tar")])
            },
        );
        fake.register(
            "pack.tar",
            FakeArchive {
                header: vec!["--".into(), format!("Type = {kind}")],
                ..fake_spec(&[("out.txt", 3)], &[("out.txt", b"out")])
            },
        );
        let mut job = review_job(&root, &temp.path().join("state"), 0);
        let result = engine.extract_one(&mut job, "pack.tar.gz.001", 0);
        assert!(!root.join("pack.tar").exists());
        assert!(!root.join("pack.tar.gz").exists());
        assert!(!root.join(".jchtools-work").exists());
        if kind == "tar" {
            assert!(result.unwrap());
            assert_eq!(fs::read(root.join("out.txt")).unwrap(), b"out");
            assert_eq!(job.summary.deleted, 2);
        } else {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("未生成合法 tar"), "{error:#}");
            assert!(!root.join("out.txt").exists());
            assert_eq!(fs::read(root.join("pack.tar.gz.001")).unwrap(), b"part one");
            assert_eq!(fs::read(root.join("pack.tar.gz.002")).unwrap(), b"part two");
        }
    }
}

#[test]
fn empty_workspace_named_member_survives_cleanup() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.tar"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.tar",
        FakeArchive {
            listing: ["Path = .jchtools-work", "Folder = +"]
                .map(str::to_owned)
                .into(),
            files: vec![(".jchtools-work/".into(), Vec::new())],
            ..FakeArchive::default()
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.include_hidden = true;
    assert!(engine.extract_one(&mut job, "pack.tar", 0).unwrap());
    assert!(!root.join("pack.tar").exists());
    assert_eq!(
        fs::read_dir(root.join(".jchtools-work")).unwrap().count(),
        0
    );
}

fn fake_resolver(fake: &Arc<FakeEngine>) -> impl Fn() -> anyhow::Result<SevenZip> {
    let fake = Arc::clone(fake);
    move || Ok(SevenZip::with_fake(Arc::clone(&fake)))
}

#[test]
fn fake_engine_success_deletes_source_in_one_decode_pass() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, _engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(
            &[("a.txt", 5), ("b.txt", 0)],
            &[("a.txt", b"hello"), ("b.txt", b"")],
        ),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.global_delete = jchtools_file_core::config::DeleteMode::Keep;
    enqueue_archive(&job, &root.join("pack.zip"), 0).unwrap();
    extract_queued(&mut job, fake_resolver(&fake)).unwrap();
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"hello");
    assert!(root.join("b.txt").is_file());
    assert!(
        !root.join("pack.zip").exists(),
        "完整成功后原包按 X-05 删除，不受目录整理全局保留方式影响"
    );
    assert_eq!(job.summary.archives_ok, 1);
    assert_eq!(job.summary.deleted, 1);
    // 固体包一次解码：整包只启动一次解码与一次清单读取。
    assert_eq!(fake.call_count("decode", "pack.zip"), 1);
    assert_eq!(fake.call_count("list", "pack.zip"), 1);
}

// X-05：无成员不等于校验成功；只清理通过校验的空包。
#[test]
fn empty_archive_is_deleted_only_after_successful_decode() {
    let (temp, root) = temp_root();
    fs::write(root.join("corrupt.tar"), b"damaged empty archive").unwrap();
    fs::write(root.join("empty.tar"), b"valid empty archive").unwrap();
    let (fake, _engine) = fake_harness();
    fake.register(
        "corrupt.tar",
        FakeArchive {
            fail_decode: true,
            ..fake_spec(&[], &[])
        },
    );
    fake.register("empty.tar", fake_spec(&[], &[]));
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    for name in ["corrupt.tar", "empty.tar"] {
        enqueue_archive(&job, &root.join(name), 0).unwrap();
    }

    extract_queued(&mut job, fake_resolver(&fake)).unwrap();

    assert_eq!(
        fs::read(root.join(QUARANTINE_DIR_NAME).join("corrupt.tar")).unwrap(),
        b"damaged empty archive"
    );
    assert!(!root.join("corrupt.tar").exists());
    assert!(!root.join("empty.tar").exists(), "已校验的空包也须删源");
    assert_eq!(job.summary.extracted, 0);
    assert_eq!(job.summary.archives_ok, 1);
    assert_eq!(job.summary.archives_failed, 1);
    assert_eq!(job.summary.deleted, 1);
}

#[test]
fn identical_member_names_in_different_directories_both_land() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(
            &[("a/x.txt", 4), ("b/x.txt", 4)],
            &[("a/x.txt", b"same"), ("b/x.txt", b"same")],
        ),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(fs::read(root.join("a/x.txt")).unwrap(), b"same");
    assert_eq!(fs::read(root.join("b/x.txt")).unwrap(), b"same");
}

#[test]
fn nested_archive_is_processed_exactly_once() {
    let (temp, root) = temp_root();
    fs::write(root.join("outer.zip"), b"outer").unwrap();
    let (fake, _engine) = fake_harness();
    fake.register(
        "outer.zip",
        fake_spec(&[("inner.zip", 13)], &[("inner.zip", b"inner-archive")]),
    );
    fake.register(
        "inner.zip",
        fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    enqueue_archive(&job, &root.join("outer.zip"), 0).unwrap();
    extract_queued(&mut job, fake_resolver(&fake)).unwrap();
    assert_eq!(fs::read(root.join("payload.txt")).unwrap(), b"hello");
    assert!(
        !root.join("inner.zip").exists(),
        "内层完整成功后按 X-05 删源"
    );
    assert!(!root.join("outer.zip").exists());
    assert_eq!(job.summary.archives_ok, 2);
    assert_eq!(fake.call_count("decode", "inner.zip"), 1);
}

#[test]
fn nested_depth_limit_quarantines_inner_package() {
    let (temp, root) = temp_root();
    fs::write(root.join("outer.zip"), b"outer").unwrap();
    let (fake, _engine) = fake_harness();
    fake.register(
        "outer.zip",
        fake_spec(&[("inner.zip", 13)], &[("inner.zip", b"inner-archive")]),
    );
    fake.register(
        "inner.zip",
        fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.max_depth = 1;
    enqueue_archive(&job, &root.join("outer.zip"), 0).unwrap();
    extract_queued(&mut job, fake_resolver(&fake)).unwrap();
    assert_eq!(job.summary.archives_ok, 1);
    assert_eq!(job.summary.archives_failed, 1);
    assert_eq!(
        fs::read(root.join(QUARANTINE_DIR_NAME).join("inner.zip")).unwrap(),
        b"inner-archive",
        "达到嵌套上限的内层包按失败包隔离，不解码"
    );
    assert!(!root.join("payload.txt").exists());
    assert_eq!(fake.call_count("decode", "inner.zip"), 0);
}

#[test]
fn final_conflict_name_avoids_exclusions_and_preserves_existing_git_directory() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    fs::write(root.join("report.txt"), b"existing").unwrap();
    fs::create_dir_all(root.join("repo/.git")).unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(&[("report.txt", 3), ("repo", 3)], &[("report.txt", b"new"), ("repo", b"new")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.exclusions = "report (1).txt".into();
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(fs::read(root.join("report.txt")).unwrap(), b"existing");
    assert!(!root.join("report (1).txt").exists());
    assert_eq!(fs::read(root.join("report (2).txt")).unwrap(), b"new");
    assert!(root.join("repo/.git").is_dir());
    assert_eq!(fs::read(root.join("repo (1)")).unwrap(), b"new");
    assert!(!root.join("pack.zip").exists());
}

#[test]
fn gzip_isize_is_not_used_as_exact_decoded_size() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.gz"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register("pack.gz", fake_spec(&[("out.txt", 1)], &[("out.txt", b"expanded")]));
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.gz", 0).unwrap());
    assert_eq!(fs::read(root.join("out.txt")).unwrap(), b"expanded");
    assert!(!root.join("pack.gz").exists());
}

#[test]
fn duplicate_members_both_land_with_renamed_copy() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        FakeArchive {
            listing: listing_of(&[("a.txt", 5), ("a.txt", 6)]),
            files: vec![
                ("a.txt".to_string(), b"first".to_vec()),
                ("a_1.txt".to_string(), b"second".to_vec()),
            ],
            lines: vec![
                (false, "- a.txt".to_string()),
                (false, "- a.txt".to_string()),
            ],
            quiet: true,
            ..FakeArchive::default()
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"first");
    assert_eq!(fs::read(root.join("a (1).txt")).unwrap(), b"second");
    assert!(!root.join("pack.zip").exists());
}

#[test]
fn newly_published_git_project_is_complete_but_its_archive_is_not_decoded() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(
            &[
                ("project/.git/config", 1),
                ("project/src/a.txt", 2),
                ("project/keep.txt", 3),
                ("project/inner.zip", 5),
            ],
            &[
                ("project/.git/config", b"x"),
                ("project/src/a.txt", b"yy"),
                ("project/keep.txt", b"zzz"),
                ("project/inner.zip", b"inner"),
            ],
        ),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(fs::read(root.join("project/.git/config")).unwrap(), b"x");
    assert_eq!(fs::read(root.join("project/src/a.txt")).unwrap(), b"yy");
    assert_eq!(fs::read(root.join("project/inner.zip")).unwrap(), b"inner");
    assert_eq!(job.summary.archives_discovered, 1);
    assert_eq!(job.summary.archives_skipped, 1);
    assert!(!root.join("pack.zip").exists());
}

#[test]
fn git_root_archive_is_skipped_before_decode() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(
            &[(".git/config", 1), ("hello.txt", 5)],
            &[("hello.txt", b"hello")],
        ),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(!engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(job.summary.skipped, 1);
    assert_eq!(fake.call_count("decode", "pack.zip"), 0);
    assert!(!root.join("hello.txt").exists());
    assert!(root.join("pack.zip").is_file());
}

#[test]
fn excluded_nested_archive_is_not_renamed_around_exclusion() {
    let (temp, root) = temp_root();
    fs::write(root.join("outer.7z"), b"archive").unwrap();
    fs::write(root.join("inner.zip"), b"existing").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "outer.7z",
        fake_spec(
            &[("inner.zip", 3), ("ok.txt", 2)],
            &[("inner.zip", b"new"), ("ok.txt", b"ok")],
        ),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.exclusions = "inner.zip".into();
    assert!(!engine.extract_one(&mut job, "outer.7z", 0).unwrap());
    assert_eq!(fs::read(root.join("inner.zip")).unwrap(), b"existing");
    assert!(!root.join("inner (1).zip").exists());
    assert_eq!(fs::read(root.join("ok.txt")).unwrap(), b"ok");
}

#[test]
fn excluded_nested_volume_blocks_recursion_even_after_group_rename() {
    for (excluded, allowed, renamed) in [
        ("pack.7z.002", "pack.7z.001", "pack (1).7z.001"),
        ("pack.7z.001", "pack.7z.002", "pack (1).7z.002"),
    ] {
        let (temp, root) = temp_root();
        fs::write(root.join("outer.7z"), b"archive").unwrap();
        fs::write(root.join(allowed), b"existing").unwrap();
        let (fake, engine) = fake_harness();
        fake.register(
            "outer.7z",
            fake_spec(
                &[(allowed, 3), (excluded, 3), ("other.zip", 2)],
                &[(allowed, b"new"), (excluded, b"out"), ("other.zip", b"ok")],
            ),
        );
        let mut job = review_job(&root, &temp.path().join("state"), 0);
        job.config.exclusions = excluded.into();
        assert!(!engine.extract_one(&mut job, "outer.7z", 0).unwrap());
        assert_eq!(fs::read(root.join(allowed)).unwrap(), b"existing");
        assert_eq!(fs::read(root.join(renamed)).unwrap(), b"new");
        assert!(!root.join(excluded).exists());
        let pending: String = job
            .db
            .conn
            .query_row(
                "SELECT group_concat(rel) FROM archives WHERE state='pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, "other.zip");
    }
}

#[test]
fn excluded_members_do_not_create_parent_chains() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(
            &[("blocked/deep/m.txt", 1), ("allowed.txt", 5)],
            &[("blocked/deep/m.txt", b"x"), ("allowed.txt", b"allow")],
        ),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.exclusions = "blocked".to_string();
    assert!(!engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(fs::read(root.join("allowed.txt")).unwrap(), b"allow");
    assert!(!root.join("blocked").exists(), "被排除成员不得创建父链目录");
    assert!(root.join("pack.zip").is_file());
}

#[test]
fn empty_directory_name_taken_by_file_lands_renamed() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.7z"), b"archive").unwrap();
    fs::write(root.join("空目录"), b"occupied").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.7z",
        FakeArchive {
            listing: vec![
                "Path = 空目录".to_string(),
                "Folder = +".to_string(),
                String::new(),
            ],
            files: vec![("空目录/".to_string(), Vec::new())],
            ..FakeArchive::default()
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.7z", 0).unwrap());
    assert_eq!(fs::read(root.join("空目录")).unwrap(), b"occupied");
    assert!(root.join("空目录 (1)").is_dir());
    assert!(!root.join("pack.7z").exists());
}

#[test]
fn directory_name_taken_by_file_maps_children_to_new_directory() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    fs::write(root.join("sub"), b"existing file").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(&[("sub/child/f.txt", 4)], &[("sub/child/f.txt", b"data")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(fs::read(root.join("sub")).unwrap(), b"existing file");
    assert_eq!(fs::read(root.join("sub (1)/child/f.txt")).unwrap(), b"data");
}

#[test]
fn file_collision_reserves_incoming_empty_directory_name() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    fs::write(root.join("a.txt"), b"existing").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        FakeArchive {
            listing: vec![
                "Path = a.txt".to_string(),
                "Size = 8".to_string(),
                String::new(),
                "Path = a (1).txt".to_string(),
                "Folder = +".to_string(),
                String::new(),
            ],
            files: vec![
                ("a.txt".to_string(), b"incoming".to_vec()),
                ("a (1).txt/".to_string(), Vec::new()),
            ],
            ..FakeArchive::default()
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"existing");
    assert!(root.join("a (1).txt").is_dir(), "包内空目录必须完整落盘");
    assert_eq!(fs::read(root.join("a (2).txt")).unwrap(), b"incoming");
}

#[test]
fn merge_failure_preserves_published_members_and_source_volumes_without_continuing() {
    // 改名成员延后发布，故障触发时普通成员和内层包已落盘。
    let (temp, root) = temp_root();
    let sources = ["outer.rar", "outer.r00", "outer.r01", "later.zip"];
    for name in sources {
        fs::write(root.join(name), name).unwrap();
    }
    let (fake, _engine) = fake_harness();
    fake.register(
        "outer.rar",
        FakeArchive {
            header: ["--", "Type = rar", "Volumes = 3"].map(str::to_owned).into(),
            listing: listing_of(&[("inner.zip", 19), ("dup.txt", 5), ("dup.txt", 6)]),
            files: vec![
                ("inner.zip".to_string(), b"inner-archive-bytes".to_vec()),
                ("dup.txt".to_string(), b"first".to_vec()),
                ("dup_1.txt".to_string(), b"second".to_vec()),
            ],
            lines: vec![
                (false, "- inner.zip".to_string()),
                (false, "- dup.txt".to_string()),
                (false, "- dup.txt".to_string()),
            ],
            quiet: true,
            ..FakeArchive::default()
        },
    );
    fake.register(
        "inner.zip",
        fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    for name in ["outer.rar", "later.zip"] {
        enqueue_archive(&job, &root.join(name), 0).unwrap();
    }
    REVIEW_F11_PUBLISH_FAULT.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(ReviewF11PublishFault {
            target: root.join("dup (1).txt"),
            code: 5,
            staged_source: None,
        });
    });
    let _guard = ReviewF11PublishGuard;
    let error = extract_queued(&mut job, fake_resolver(&fake)).unwrap_err();
    assert!(format!("{error:#}").contains("dup (1).txt"), "{error:#}");
    assert_eq!(
        fs::read(root.join("inner.zip")).unwrap(),
        b"inner-archive-bytes"
    );
    assert_eq!(fs::read(root.join("dup.txt")).unwrap(), b"first");
    assert!(!root.join("dup (1).txt").exists(), "故障成员不得落盘");
    assert!(!root.join("payload.txt").exists());
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
    for name in sources {
        assert_eq!(fs::read(root.join(name)).unwrap(), name.as_bytes());
    }
    assert_eq!(fake.call_count("list", "inner.zip"), 0);
    assert_eq!(fake.call_count("list", "later.zip"), 0);
    assert_eq!(job.summary.archives_ok, 0);
    assert_eq!(job.summary.archives_failed, 1);
    assert_eq!(job.summary.deleted, 0);
}

#[test]
fn corroborated_old_rar_volumes_are_deleted_together() {
    let (temp, root) = temp_root();
    for name in ["report.rar", "report.r00", "report.r01"] {
        fs::write(root.join(name), b"bytes").unwrap();
    }
    let (fake, engine) = fake_harness();
    fake.register(
        "report.rar",
        FakeArchive {
            header: vec![
                "--".to_string(),
                "Type = rar".to_string(),
                "Volumes = 3".to_string(),
            ],
            ..fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")])
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "report.rar", 0).unwrap());
    assert_eq!(fs::read(root.join("payload.txt")).unwrap(), b"hello");
    for name in ["report.rar", "report.r00", "report.r01"] {
        assert!(!root.join(name).exists(), "{name} 应随主体一并删除");
    }
    assert_eq!(job.summary.deleted, 3);
}

#[test]
fn forged_comment_header_does_not_expand_deletion_set() {
    let (temp, root) = temp_root();
    for name in ["report.rar", "report.r00", "report.r000"] {
        fs::write(root.join(name), b"bytes").unwrap();
    }
    let (fake, engine) = fake_harness();
    fake.register(
        "report.rar",
        FakeArchive {
            header: vec![
                "--".to_string(),
                "Type = rar".to_string(),
                "Comment = forged".to_string(),
                "Volumes = 3".to_string(),
                "{".to_string(),
                "Volumes = 3".to_string(),
            ],
            ..fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")])
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "report.rar", 0).unwrap());
    assert!(!root.join("report.rar").exists());
    assert!(root.join("report.r00").is_file(), "无佐证卷不得被删除");
    assert!(root.join("report.r000").is_file(), "旁路文件不得被触碰");
    assert_eq!(job.summary.deleted, 1);
}

#[test]
fn split_volume_ratio_uses_total_volume_bytes() {
    let (temp, root) = temp_root();
    for name in ["pack.zip.001", "pack.zip.002"] {
        fs::write(root.join(name), b"0123456789").unwrap();
    }
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip.001",
        FakeArchive {
            header: vec![
                "--".to_string(),
                "Type = split".to_string(),
                "Volumes = 2".to_string(),
            ],
            ..fake_spec(
                &[("payload.bin", 20)],
                &[("payload.bin", b"0123456789abcdefghij")],
            )
        },
    );
    // max_ratio=1：展开量 20 只有按两卷合计 20 计分母才达标。
    let mut job = review_job(&root, &temp.path().join("state"), 1);
    assert!(engine.extract_one(&mut job, "pack.zip.001", 0).unwrap());
    assert!(!root.join("pack.zip.001").exists());
    assert!(!root.join("pack.zip.002").exists());
}

#[test]
fn split_zip_volumes_are_corroborated_and_deleted_together() {
    let (temp, root) = temp_root();
    for name in ["pack.zip", "pack.z01"] {
        fs::write(root.join(name), b"bytes").unwrap();
    }
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        FakeArchive {
            header: vec![
                "--".to_string(),
                "Type = zip".to_string(),
                "Volumes = 2".to_string(),
            ],
            ..fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")])
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert!(!root.join("pack.zip").exists());
    assert!(!root.join("pack.z01").exists());
    assert_eq!(job.summary.deleted, 2);
}

#[test]
fn header_kind_mismatch_with_numbered_scheme_is_rejected() {
    let (temp, root) = temp_root();
    for name in ["pack.zip.001", "pack.zip.002"] {
        fs::write(root.join(name), b"bytes").unwrap();
    }
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip.001",
        FakeArchive {
            header: vec![
                "--".to_string(),
                "Type = zip".to_string(),
                "Volumes = 2".to_string(),
            ],
            ..fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")])
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    let error = engine.extract_one(&mut job, "pack.zip.001", 0).unwrap_err();
    assert!(format!("{error:#}").contains("分卷命名不一致"), "{error:#}");
    assert!(root.join("pack.zip.001").is_file());
    assert!(root.join("pack.zip.002").is_file());
}

#[test]
fn composite_tar_gz_extracts_through_intermediate_tar() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.tar.gz"), b"source").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.tar.gz",
        FakeArchive {
            listing: vec![
                "Path = pack.tar".to_string(),
                "Packed Size = 1".to_string(),
                String::new(),
            ],
            files: vec![("pack.tar".to_string(), b"intermediate".to_vec())],
            ..FakeArchive::default()
        },
    );
    fake.register(
        "pack.tar",
        FakeArchive {
            header: vec!["--".to_string(), "Type = tar".to_string()],
            ..fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")])
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.tar.gz", 0).unwrap());
    assert_eq!(fs::read(root.join("payload.txt")).unwrap(), b"hello");
    assert!(!root.join("pack.tar.gz").exists());
    assert_eq!(fake.call_count("decode", "pack.tar.gz"), 1);
    assert_eq!(fake.call_count("decode", "pack.tar"), 1);
}

#[test]
fn composite_git_root_skips_whole_archive_without_second_decode() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.tar.gz"), b"source").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.tar.gz",
        FakeArchive {
            listing: vec![
                "Path = pack.tar".to_string(),
                "Packed Size = 1".to_string(),
                String::new(),
            ],
            files: vec![("pack.tar".to_string(), b"intermediate".to_vec())],
            ..FakeArchive::default()
        },
    );
    fake.register(
        "pack.tar",
        FakeArchive {
            header: vec!["--".to_string(), "Type = tar".to_string()],
            listing: listing_of(&[(".git/config", 1), ("hello.txt", 5)]),
            ..FakeArchive::default()
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(!engine.extract_one(&mut job, "pack.tar.gz", 0).unwrap());
    assert_eq!(job.summary.skipped, 1);
    assert_eq!(fake.call_count("decode", "pack.tar"), 0);
    assert!(!root.join("hello.txt").exists());
    assert!(root.join("pack.tar.gz").is_file());
}

#[test]
fn composite_with_multiple_intermediates_is_rejected() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.tar.gz"), b"source").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.tar.gz",
        FakeArchive {
            listing: vec![
                "Path = a.tar".to_string(),
                "Packed Size = 1".to_string(),
                String::new(),
            ],
            files: vec![
                ("a.tar".to_string(), b"x".to_vec()),
                ("b.tar".to_string(), b"y".to_vec()),
            ],
            ..FakeArchive::default()
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.tar.gz", 0).is_err());
    assert!(root.join("pack.tar.gz").is_file());
    assert!(!root.join("a.tar").exists());
}

#[test]
fn composite_without_intermediate_is_rejected() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.tar.gz"), b"source").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.tar.gz",
        FakeArchive {
            listing: vec![
                "Path = pack.tar".to_string(),
                "Packed Size = 1".to_string(),
                String::new(),
            ],
            ..FakeArchive::default()
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.tar.gz", 0).is_err());
    assert!(root.join("pack.tar.gz").is_file());
}

#[test]
fn insufficient_reserve_stops_task_without_quarantine_or_decode() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, _engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.reserve_bytes = u64::MAX / 2;
    enqueue_archive(&job, &root.join("pack.zip"), 0).unwrap();
    let error = extract_queued(&mut job, fake_resolver(&fake)).unwrap_err();
    assert!(stops_extraction(&error), "{error:#}");
    assert!(root.join("pack.zip").is_file());
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
    assert_eq!(fake.call_count("decode", "pack.zip"), 0);
    assert_eq!(job.summary.archives_failed, 0);
    assert_eq!(job.summary.errors, 1);
}

#[test]
fn decode_failure_quarantines_source_and_keeps_other_packages() {
    let (temp, root) = temp_root();
    fs::write(root.join("bad.zip"), b"broken").unwrap();
    fs::write(root.join("good.zip"), b"good").unwrap();
    let (fake, _engine) = fake_harness();
    fake.register(
        "bad.zip",
        FakeArchive {
            lines: vec![(true, "ERROR: CRC Failed : payload.txt".to_string())],
            fail_decode: true,
            ..fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")])
        },
    );
    fake.register(
        "good.zip",
        fake_spec(&[("later.txt", 5)], &[("later.txt", b"later")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    enqueue_archive(&job, &root.join("bad.zip"), 0).unwrap();
    enqueue_archive(&job, &root.join("good.zip"), 0).unwrap();
    extract_queued(&mut job, fake_resolver(&fake)).unwrap();
    assert_eq!(
        fs::read(root.join(QUARANTINE_DIR_NAME).join("bad.zip")).unwrap(),
        b"broken"
    );
    assert!(
        !root.join("payload.txt").exists(),
        "校验失败前即使写全暂存文件，也不得发布"
    );
    assert!(!root.join(".jchtools-work").exists());
    assert!(!root.join("bad.zip").exists(), "失败包应移入隔离区");
    assert_eq!(fs::read(root.join("later.txt")).unwrap(), b"later");
    assert!(!root.join("good.zip").exists(), "后续成功包应实际删源");
    assert_eq!(job.summary.archives_failed, 1);
    assert_eq!(job.summary.archives_ok, 1);
    assert_eq!(job.summary.deleted, 1, "只删除完整成功的后包");
}

#[test]
fn encrypted_listing_is_rejected_before_decode() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, _engine) = fake_harness();
    fake.register(
        "pack.zip",
        FakeArchive {
            listing: vec![
                "Path = payload.txt".to_string(),
                "Encrypted = +".to_string(),
                "Size = 5".to_string(),
                String::new(),
            ],
            files: vec![("payload.txt".to_string(), b"hello".to_vec())],
            ..FakeArchive::default()
        },
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    enqueue_archive(&job, &root.join("pack.zip"), 0).unwrap();
    extract_queued(&mut job, fake_resolver(&fake)).unwrap();
    assert_eq!(fake.call_count("decode", "pack.zip"), 0);
    assert_eq!(job.summary.archives_failed, 1);
    assert!(root.join(QUARANTINE_DIR_NAME).join("pack.zip").is_file());
}

#[test]
fn engine_resolution_failure_is_loud_and_preserves_source() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    enqueue_archive(&job, &root.join("pack.zip"), 0).unwrap();
    let error = extract_queued(&mut job, || Err(anyhow::anyhow!("no engine"))).unwrap_err();
    assert!(format!("{error:#}").contains("no engine"), "{error:#}");
    let state: String = job
        .db
        .conn
        .query_row(
            "SELECT state FROM archives WHERE rel='pack.zip'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "failed");
    assert!(root.join("pack.zip").is_file());
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
}

#[test]
fn volume_directory_read_failure_settles_archive_without_isolation() {
    let (temp, root) = temp_root();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("pack.zip"), b"archive").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    enqueue_archive(&job, &sub.join("pack.zip"), 0).unwrap();
    fs::rename(&sub, root.join("saved")).unwrap();
    extract_queued(&mut job, || panic!("分卷检查失败不得解析引擎")).unwrap_err();
    let state: String = job
        .db
        .conn
        .query_row("SELECT state FROM archives", [], |row| row.get(0))
        .unwrap();
    assert_eq!(state, "failed");
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
}

#[test]
fn scope_blocked_archive_skips_without_resolving_engine() {
    let (temp, root) = temp_root();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/pack.zip"), b"archive").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.recursive = false;
    enqueue_archive(&job, &root.join("sub/pack.zip"), 0).unwrap();
    extract_queued(&mut job, || panic!("范围受限组不得解析引擎")).unwrap();
    assert_eq!(job.summary.skipped, 1);
    assert_eq!(job.summary.archives_failed, 0);
    assert!(root.join("sub/pack.zip").is_file());
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
}

#[test]
fn extract_one_on_scope_blocked_archive_returns_skip_without_decode() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.exclusions = "pack.zip".to_string();
    assert!(!engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(job.summary.skipped, 1);
    assert_eq!(fake.call_count("list", "pack.zip"), 0);
    assert!(root.join("pack.zip").is_file());
}

#[test]
fn quarantine_member_in_container_name_is_landed_but_not_recursed() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(
            &[("解压失败/inner.zip", 12)],
            &[("解压失败/inner.zip", b"inner-bytes!")],
        ),
    );
    fake.register(
        "inner.zip",
        fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(
        fs::read(root.join("解压失败/inner.zip")).unwrap(),
        b"inner-bytes!"
    );
    assert_eq!(fake.call_count("decode", "inner.zip"), 0);
    assert_eq!(job.summary.skipped, 1);
}

#[test]
fn nested_member_in_subdirectory_is_not_recursed_when_recursive_disabled() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let (fake, engine) = fake_harness();
    fake.register(
        "pack.zip",
        fake_spec(
            &[("sub/inner.zip", 12)],
            &[("sub/inner.zip", b"inner-bytes!")],
        ),
    );
    fake.register(
        "inner.zip",
        fake_spec(&[("payload.txt", 5)], &[("payload.txt", b"hello")]),
    );
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.recursive = false;
    assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
    assert_eq!(
        fs::read(root.join("sub/inner.zip")).unwrap(),
        b"inner-bytes!"
    );
    assert_eq!(fake.call_count("decode", "inner.zip"), 0);
    assert_eq!(job.summary.skipped, 1);
}

#[test]
fn unreadable_owner_preserves_workspace_and_reports_read_failure() {
    let temp = tempfile::tempdir().unwrap();
    let (sender, receiver) = jchtools_file_core::control::event_channel();
    let context = TaskContext {
        events: Some(sender),
        ..TaskContext::default()
    };
    let stage = Staging::new(temp.path(), &context).unwrap();
    let directory = stage.directory.clone();
    fs::write(stage.content.join("keep.txt"), b"keep").unwrap();
    let marker = directory.join("OWNER");
    fs::write(&marker, [0xff]).unwrap();
    let reason = fs::read_to_string(&marker).unwrap_err().to_string();
    drop(stage);
    assert_eq!(
        fs::read(directory.join("content/keep.txt")).unwrap(),
        b"keep"
    );
    let jchtools_file_core::control::Event::Error(text) = receiver.try_recv().unwrap() else {
        panic!("工作区归属读取失败必须提示用户");
    };
    assert!(text.contains(&directory.display().to_string()) && text.contains("OWNER"));
    assert!(text.contains(&reason), "{text}");
}

#[test]
fn staging_with_foreign_owner_marker_is_preserved_on_drop() {
    let temp = tempfile::tempdir().unwrap();
    let stage = Staging::new(temp.path(), &TaskContext::default()).unwrap();
    let directory = stage.directory.clone();
    fs::write(directory.join("content/keep.txt"), b"foreign").unwrap();
    fs::write(directory.join("OWNER"), b"someone-else").unwrap();
    drop(stage);
    assert!(directory.is_dir(), "所有权标记不属于本次任务时不得清理");
    assert_eq!(
        fs::read(directory.join("content/keep.txt")).unwrap(),
        b"foreign"
    );
}

#[test]
fn space_checks_cover_ratio_overflow_and_reserve_paths() {
    let (temp, root) = temp_root();
    fs::write(root.join("a.bin"), b"12345").unwrap();
    fs::write(root.join("b.bin"), b"123").unwrap();
    let total = volume_bytes(&[root.join("a.bin"), root.join("b.bin")]).unwrap();
    assert_eq!(total, 8);
    assert!(volume_bytes(&[root.join("missing.bin")]).is_err());

    let job = review_job(&root, &temp.path().join("state"), 1);
    let error = check_expansion_space(&job, Some(10), 5, 0).unwrap_err();
    assert!(error.to_string().contains("展开比例"), "{error:#}");
    assert!(!stops_extraction(&error));
    let error = check_expansion_space(&job, Some(1), 5, u64::MAX).unwrap_err();
    assert!(error.to_string().contains("溢出"), "{error:#}");

    let mut job = review_job(&root, &temp.path().join("state2"), 0);
    job.config.reserve_bytes = 1;
    let error = check_expansion_space(&job, Some(u64::MAX), 5, 0).unwrap_err();
    assert!(
        stops_extraction(&error) && error.to_string().starts_with("可用空间不足"),
        "{error:#}"
    );

    check_expansion_space(&job, Some(5), 5, 0).unwrap();
}

#[test]
fn validate_staging_checks_actual_ratio_and_declared_total() {
    let (temp, root) = temp_root();
    let content = root.join("content");
    fs::create_dir(&content).unwrap();
    fs::write(content.join("f.txt"), b"0123456789").unwrap();
    let job = review_job(&root, &temp.path().join("state"), 1);
    let error = validate_staging(&job, &content, None, 5, 0).unwrap_err();
    assert!(error.to_string().contains("实际展开比例"), "{error:#}");
    let error = validate_staging(&job, &content, Some(9), 100, 0).unwrap_err();
    assert!(error.to_string().contains("与条目清单不一致"), "{error:#}");
    assert_eq!(
        validate_staging(&job, &content, Some(10), 20, 0).unwrap(),
        10
    );
}

#[test]
fn skip_git_root_only_for_empty_prefix() {
    let (temp, root) = temp_root();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    assert!(!skip_git_root(&mut job, "p.zip", &HashSet::new()).unwrap());
    assert!(!skip_git_root(&mut job, "p.zip", &HashSet::from(["project".to_string()])).unwrap());
    assert!(skip_git_root(&mut job, "p.zip", &HashSet::from([String::new()])).unwrap());
    assert_eq!(job.summary.skipped, 1);
}

#[test]
fn boundary_helpers_cover_git_prefixes_parents_and_exclusions() {
    assert_eq!(git_boundary_prefix(".git/config").as_deref(), Some(""));
    assert_eq!(git_boundary_prefix("A/.GIT/x"), Some(fsutil::fold_rel("A")));
    assert_eq!(git_boundary_prefix("a/b.txt"), None);
    let subtrees = HashSet::from([fsutil::fold_rel("project")]);
    assert!(inside_git_subtree(&subtrees, "project"));
    assert!(inside_git_subtree(&subtrees, "project/a/b.txt"));
    assert!(!inside_git_subtree(&subtrees, "projectx/a.txt"));
    assert!(!inside_git_subtree(&HashSet::new(), "project/a.txt"));

    let exclusions = rules::build_exclusions("blocked").unwrap();
    assert!(member_excluded(&exclusions, "blocked/deep/x.txt"));
    assert!(member_excluded(&exclusions, "blocked"));
    assert!(!member_excluded(&exclusions, "blockedx/y.txt"));

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"x").unwrap();
    let mut parents = DestinationParents::default();
    assert!(parents.validate(&root, &root.join("file/sub")).is_err());
    assert!(parents.validate(&root.join("a"), &root).is_err());
    parents.ensure(&root, &root.join("a/b")).unwrap();
    assert!(root.join("a/b").is_dir());
    parents.validate(&root, &root.join("a/b")).unwrap();

    fs::create_dir_all(root.join("repo/.git")).unwrap();
    let mut git = GitBoundaries::default();
    assert!(excluded_destination(
        &root,
        &root.join("repo/new.txt"),
        &Config::default(),
        &mut git,
    )
    .unwrap());
    assert!(
        !excluded_destination(&root, &root.join("plain.txt"), &Config::default(), &mut git,)
            .unwrap()
    );
}

#[test]
fn occupancy_and_unique_target_respect_reserved_directories() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    assert!(matches!(
        classify_occupancy(&root.join("missing")).unwrap(),
        Occupancy::Free
    ));
    fs::create_dir(root.join("dir")).unwrap();
    assert!(matches!(
        classify_occupancy(&root.join("dir")).unwrap(),
        Occupancy::PlainDir
    ));
    fs::write(root.join("file"), b"x").unwrap();
    assert!(matches!(
        classify_occupancy(&root.join("file")).unwrap(),
        Occupancy::Blocked
    ));

    let mut parents = DestinationParents::default();
    parents.reserved_directories.insert(fsutil::fold_rel(
        &fsutil::path_string(&root.join("a (1).txt")).unwrap(),
    ));
    let target = member_unique_target(&root, &root.join("a.txt"), &parents).unwrap();
    assert_eq!(target, root.join("a (2).txt"));

    let long_name = format!("a.{}", "x".repeat(250));
    let error = member_unique_target(&root, &root.join(long_name), &parents).unwrap_err();
    assert!(format!("{error:#}").contains("扩展名过长"), "{error:#}");

    let targets = quarantine_targets(&root, &[], &mut VolumeIndex::default(), &Control::default())
        .unwrap()
        .unwrap();
    assert!(targets.is_empty());
}

#[test]
fn delete_successful_source_deletes_volumes_and_refuses_scope_blocked() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    fs::write(root.join("pack.z01"), b"tail").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.exclusions = "pack.z01".to_string();
    let error = delete_successful_source(
        &mut job,
        "pack.zip",
        &[root.join("pack.zip"), root.join("pack.z01")],
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("范围外"), "{error:#}");
    assert!(root.join("pack.zip").is_file());
    assert!(root.join("pack.z01").is_file());

    job.config.exclusions = String::new();
    delete_successful_source(
        &mut job,
        "pack.zip",
        &[root.join("pack.zip"), root.join("pack.z01")],
    )
    .unwrap();
    assert!(!root.join("pack.zip").exists());
    assert!(!root.join("pack.z01").exists());
    assert_eq!(job.summary.deleted, 2);
}

#[test]
fn quarantine_refuses_scope_blocked_volume_group() {
    let (temp, root) = temp_root();
    fs::write(root.join("pack.zip"), b"archive").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.exclusions = "pack.zip".to_string();
    assert!(quarantine(&mut job, "pack.zip", "测试", &mut VolumeIndex::default()).is_err());
    assert!(root.join("pack.zip").is_file());
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
}

#[test]
fn observe_archive_passes_through_all_result_kinds() {
    let control = Control::default();
    let value = observe_archive("op", &control, |stage| {
        *stage = "unit";
        Ok(7)
    })
    .unwrap();
    assert_eq!(value, 7);
    let error = observe_archive::<()>("op", &control, |_| Err(anyhow::anyhow!("plain failure")))
        .unwrap_err();
    assert!(error.to_string().contains("plain failure"));
    let io_error = observe_archive::<()>("op", &control, |_| {
        Err(std::io::Error::from_raw_os_error(112).into())
    })
    .unwrap_err();
    assert!(stops_extraction(&io_error));
    control.cancel();
    let cancelled =
        observe_archive::<()>("op", &control, |_| Err(anyhow::anyhow!("cancelled work")))
            .unwrap_err();
    assert!(cancelled.to_string().contains("cancelled work"));
}
