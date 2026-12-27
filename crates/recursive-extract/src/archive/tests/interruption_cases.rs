use super::*;

fn run_queue(job: &mut Job, fake: &Arc<FakeEngine>) -> anyhow::Result<()> {
    extract_queued(job, || Ok(SevenZip::with_fake(Arc::clone(fake))))
}

#[test]
fn missing_explicit_engine_leaves_sources_and_records_task_failure() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let state = temp.path().join("state");
    let missing = temp.path().join("missing-engine");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("pack.zip"), b"keep").unwrap();
    let error = crate::engine::extract_run_at(
        &root,
        Config::default(),
        TaskContext::default(),
        &state,
        Some(&missing),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("指定的测试解压引擎不存在"),
        "{error:#}"
    );
    assert_eq!(fs::read(root.join("pack.zip")).unwrap(), b"keep");
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
    let directory = fs::read_dir(jchtools_file_core::task::task_directories(&state).unwrap())
        .unwrap()
        .next()
        .expect("失败任务也必须保留状态库")
        .unwrap()
        .path();
    let db = Database::open_existing(&directory).unwrap();
    assert_eq!(db.get::<String>("status").unwrap(), "failed");
    assert_eq!(db.summary().unwrap().deleted, 0);
}

fn archive_state(job: &Job, name: &str) -> String {
    job.db
        .conn
        .query_row("SELECT state FROM archives WHERE rel=?1", [name], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn nested_registration_failure_preserves_both_published_member_and_outer_source() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("outer.zip"), b"outer").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    enqueue_archive(&job, &root.join("outer.zip"), 0).unwrap();
    job.db
        .conn
        .execute_batch(
            "CREATE TRIGGER reject_nested BEFORE INSERT ON archives
         WHEN NEW.rel='nested.zip' BEGIN SELECT RAISE(FAIL, 'test queue write failure'); END;",
        )
        .unwrap();
    let (fake, _) = fake_harness();
    fake.register(
        "outer.zip",
        fake_spec(&[("nested.zip", 5)], &[("nested.zip", b"inner")]),
    );
    let error = run_queue(&mut job, &fake).unwrap_err();
    assert!(format!("{error:#}").contains("test queue write failure"));
    assert_eq!(fs::read(root.join("nested.zip")).unwrap(), b"inner");
    assert_eq!(fs::read(root.join("outer.zip")).unwrap(), b"outer");
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
    assert_eq!(archive_state(&job, "outer.zip"), "failed");
    assert_eq!(job.summary.archives_ok, 0);
    assert_eq!(job.summary.deleted, 0);
    let reason: String = job
        .db
        .conn
        .query_row(
            "SELECT reason FROM events WHERE source='outer.zip' AND result='中止'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(reason.contains("test queue write failure"), "{reason}");
}

#[test]
fn known_extraction_size_larger_than_disk_stops_without_publishing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("large.zip"), b"archive").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    enqueue_archive(&job, &root.join("large.zip"), 0).unwrap();
    let (fake, _) = fake_harness();
    fake.register(
        "large.zip",
        fake_spec(&[("out.txt", u64::MAX)], &[("out.txt", b"no")]),
    );
    let error = run_queue(&mut job, &fake).unwrap_err();
    assert!(
        stops_extraction(&error) && error.to_string().contains("本包需"),
        "{error:#}"
    );
    let detail: String = job.db.conn.query_row(
        "SELECT reason FROM events WHERE source='large.zip' AND result='中止'",
        [], |row| row.get(0),
    ).unwrap();
    assert!(detail.contains("本包需") && detail.contains("保留原包"), "{detail}");
    assert_eq!(fs::read(root.join("large.zip")).unwrap(), b"archive");
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
    assert!(!root.join("out.txt").exists());
}

#[test]
fn reserve_shortfall_stops_before_missing_volume_isolation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("missing.7z.002"), b"tail").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    job.config.reserve_bytes = u64::MAX;
    enqueue_archive(&job, &root.join("missing.7z.002"), 0).unwrap();
    let (fake, _) = fake_harness();
    let error = run_queue(&mut job, &fake).unwrap_err();
    assert!(error.to_string().contains("可用空间不足"), "{error:#}");
    assert_eq!(fs::read(root.join("missing.7z.002")).unwrap(), b"tail");
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
}

#[test]
fn cancel_during_decode_preserves_current_and_pending_sources() {
    let temp = tempfile::tempdir().unwrap();
    let mut job = review_job(temp.path(), &temp.path().join("state"), 0);
    for name in ["current.zip", "later.zip"] {
        fs::write(job.root.join(name), name).unwrap();
        enqueue_archive(&job, &job.root.join(name), 0).unwrap();
    }
    let (fake, _) = fake_harness();
    fake.register(
        "current.zip",
        FakeArchive {
            cancel_decode: true,
            ..fake_spec(&[("ready.txt", 5)], &[("ready.txt", b"ready")])
        },
    );
    let error = run_queue(&mut job, &fake).unwrap_err();
    assert!(error.to_string().starts_with("任务已取消"), "{error:#}");
    assert_eq!(archive_state(&job, "current.zip"), "failed");
    assert_eq!(archive_state(&job, "later.zip"), "pending");
    for name in ["current.zip", "later.zip"] {
        assert_eq!(fs::read(job.root.join(name)).unwrap(), name.as_bytes());
    }
    for path in ["ready.txt", QUARANTINE_DIR_NAME, ".jchtools-work"] {
        assert!(!job.root.join(path).exists(), "{path}");
    }
    assert_eq!(job.summary.archives_failed, 0);
    assert_eq!(job.summary.deleted, 0);
}

#[test]
fn partially_extracted_archive_is_quarantined_without_leaving_excluded_tree() {
    for container_blocked in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        fs::create_dir(&root).unwrap();
        let mut job = review_job(&root, &temp.path().join("state"), 0);
        job.config.exclusions = "excluded".into();
        for name in ["partial.zip", "next.zip"] {
            fs::write(root.join(name), name).unwrap();
            enqueue_archive(&job, &root.join(name), 0).unwrap();
        }
        let container = root.join(QUARANTINE_DIR_NAME);
        if container_blocked {
            fs::write(&container, b"user file").unwrap();
        }
        let (fake, _) = fake_harness();
        fake.register(
            "partial.zip",
            fake_spec(
                &[("excluded/item.txt", 3), ("partial.txt", 2)],
                &[("excluded/item.txt", b"out"), ("partial.txt", b"in")],
            ),
        );
        fake.register(
            "next.zip",
            fake_spec(&[("next.txt", 4)], &[("next.txt", b"next")]),
        );
        run_queue(&mut job, &fake).unwrap();
        assert_eq!(fs::read(root.join("partial.txt")).unwrap(), b"in");
        assert_eq!(fs::read(root.join("next.txt")).unwrap(), b"next");
        assert!(!root.join("excluded").exists());
        assert_eq!(job.summary.archives_failed, 1);
        assert_eq!(job.summary.archives_ok, 1);
        assert_eq!(job.summary.deleted, 1);
        assert_eq!(
            job.summary.archives_quarantined,
            u64::from(!container_blocked)
        );
        if container_blocked {
            assert_eq!(fs::read(root.join("partial.zip")).unwrap(), b"partial.zip");
            assert_eq!(fs::read(container).unwrap(), b"user file");
            let reason: String = job
                .db
                .conn
                .query_row(
                    "SELECT reason FROM events WHERE source='partial.zip' AND result='隔离失败'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                reason.contains("未移动源项") && reason.contains("同名文件"),
                "{reason}"
            );
        } else {
            assert_eq!(
                fs::read(container.join("partial.zip")).unwrap(),
                b"partial.zip"
            );
            assert!(!root.join("partial.zip").exists());
        }
    }
}

#[cfg(windows)]
#[test]
fn locked_volume_stops_source_disposal_after_first_delete() {
    use std::os::windows::fs::OpenOptionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    for name in ["pack.rar", "pack.r00", "pack.r01", "later.zip"] {
        fs::write(root.join(name), name).unwrap();
    }
    let _reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(root.join("pack.r00"))
        .unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    for name in ["pack.rar", "later.zip"] {
        enqueue_archive(&job, &root.join(name), 0).unwrap();
    }
    let (fake, _) = fake_harness();
    fake.register(
        "pack.rar",
        FakeArchive {
            header: ["--", "Type = rar", "Volumes = 3"]
                .map(str::to_owned)
                .into(),
            ..fake_spec(&[("landed.txt", 3)], &[("landed.txt", b"yes")])
        },
    );
    let error = run_queue(&mut job, &fake).unwrap_err();
    let reason = error.to_string();
    assert!(
        reason.contains("pack.r00") && reason.contains("pack.r01") && reason.contains("已删除"),
        "{reason}"
    );
    assert_eq!(fs::read(root.join("landed.txt")).unwrap(), b"yes");
    assert!(!root.join("pack.rar").exists());
    assert!(!root.join(QUARANTINE_DIR_NAME).exists());
    for name in ["pack.r00", "pack.r01", "later.zip"] {
        assert_eq!(fs::read(root.join(name)).unwrap(), name.as_bytes());
    }
    assert_eq!(archive_state(&job, "pack.rar"), "failed");
    assert_eq!(archive_state(&job, "later.zip"), "pending");
    assert_eq!(job.summary.deleted, 1);
    assert_eq!(job.summary.archives_ok, 0);
    assert_eq!(job.summary.archives_failed, 0);
}

#[test]
fn published_tail_only_families_are_quarantined_and_not_decoded() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("outer.zip"), b"outer").unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    enqueue_archive(&job, &root.join("outer.zip"), 0).unwrap();
    let (fake, _) = fake_harness();
    let files: &[(&str, &[u8])] = &[
        ("nested/parts.part02.rar", b"first family a"),
        ("nested/parts.part03.rar", b"first family b"),
        ("nested/old.r00", b"second family a"),
        ("nested/old.r01", b"second family b"),
        ("nested/numbered.part2.rar.002", b"numbered family"),
        ("nested/same.7z.001/", b""),
        ("nested/same.7z.002", b"no first volume"),
    ];
    let listing: Vec<_> = files
        .iter()
        .map(|(name, bytes)| (*name, bytes.len() as u64))
        .collect();
    fake.register("outer.zip", fake_spec(&listing, files));
    run_queue(&mut job, &fake).unwrap();
    assert_eq!(job.summary.archives_ok, 1);
    assert_eq!(job.summary.archives_failed, 4);
    assert_eq!(job.summary.archives_quarantined, 6);
    assert!(root.join("nested/same.7z.001").is_dir());
    for (name, bytes) in files.iter().filter(|(name, _)| !name.ends_with('/')) {
        let name = name.strip_prefix("nested/").unwrap();
        assert_eq!(
            fs::read(root.join(QUARANTINE_DIR_NAME).join(name)).unwrap(),
            *bytes
        );
        assert_eq!(fake.call_count("list", name), 0);
    }
}
