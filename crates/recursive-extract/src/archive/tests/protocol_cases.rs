use super::*;

// 离线解析器 UT：直接喂 7-Zip 输出行序列，覆盖清单解析、档案头解析与
// 解码输出观察，不启动任何外部引擎。

fn listing_parser(max_entries: u64) -> ListingParser {
    ListingParser::new(PathBuf::from("pack.zip"), max_entries)
}

fn feed_listing(parser: &mut ListingParser, lines: &[&str]) -> anyhow::Result<()> {
    for line in lines {
        parser.feed(false, line)?;
    }
    Ok(())
}

#[test]
fn listing_totals_sizes_and_directory_zero() {
    let mut parser = listing_parser(10);
    feed_listing(
        &mut parser,
        &[
            "Path = dir",
            "Folder = +",
            "Size = 99",
            "",
            "Path = dir/f.txt",
            "Size = 3",
            "",
            "Path = g.txt",
            "Size = 4",
        ],
    )
    .unwrap();
    let listing = parser.finish().unwrap();
    assert_eq!(listing.total, 7, "目录条目大小一律按 0 计入总量");
    assert!(listing.sizes_complete);
    assert!(listing.git_subtrees.is_empty());
}

#[test]
fn listing_missing_size_marks_incomplete_and_packed_only_stream_synthesizes_name() {
    let mut parser = ListingParser::new(PathBuf::from("pack.gz"), 10);
    feed_listing(
        &mut parser,
        &[
            "Packed Size = 10",
            "",
            "Path = nosize.bin",
            "Folder = -",
            "",
        ],
    )
    .unwrap();
    let listing = parser.finish().unwrap();
    assert_eq!(listing.total, 0);
    assert!(!listing.sizes_complete);
}

#[test]
fn listing_unrelated_block_without_path_is_skipped() {
    let mut parser = listing_parser(10);
    feed_listing(&mut parser, &["Comment = hello", "Other = x", ""]).unwrap();
    let listing = parser.finish().unwrap();
    assert_eq!(listing.total, 0);
    assert!(listing.sizes_complete, "无关块不得把条目误记为缺大小");
}

#[test]
fn listing_root_entries_count_toward_limit() {
    let mut parser = listing_parser(1);
    feed_listing(&mut parser, &["Path = .", "Folder = +", ""]).unwrap();
    let error = feed_listing(&mut parser, &["Path = ./", "Folder = +", ""]).unwrap_err();
    assert!(error.to_string().contains("条目数量超过"), "{error:#}");
}

#[test]
fn listing_rejects_unsafe_members() {
    let cases: &[(&[&str], &str)] = &[
        (&["Path = $RECYCLE.BIN/x.txt", "Size = 1", ""], "系统目录"),
        (
            &["Path = System Volume Information/x", "Size = 1", ""],
            "系统目录",
        ),
        (&["Path = a.txt", "Encrypted = +", "Size = 1", ""], "加密"),
        (
            &["Path = a.txt", "Symbolic Link = target", "Size = 1", ""],
            "链接",
        ),
        (
            &["Path = a.txt", "Hard Link = target", "Size = 1", ""],
            "链接",
        ),
        (
            &["Path = a.txt", "Reparse = target", "Size = 1", ""],
            "链接",
        ),
        (
            &["Path = a.txt", "Alternate Stream = data", "Size = 1", ""],
            "链接",
        ),
        (
            &["Path = a.txt", "Attributes = lrwxrwxrwx", "Size = 1", ""],
            "Unix 符号链接",
        ),
    ];
    for (lines, needle) in cases {
        let mut parser = listing_parser(10);
        let error = feed_listing(&mut parser, lines)
            .and_then(|()| parser.finish().map(|_| ()))
            .unwrap_err();
        assert!(error.to_string().contains(needle), "{lines:?}: {error:#}");
    }
}

#[test]
fn listing_allows_dash_alternate_stream_placeholder() {
    let mut parser = listing_parser(10);
    feed_listing(
        &mut parser,
        &["Path = a.txt", "Alternate Stream = -", "Size = 2", ""],
    )
    .unwrap();
    assert_eq!(parser.finish().unwrap().total, 2);
}

#[test]
fn listing_rejects_invalid_member_path_and_size() {
    let mut parser = listing_parser(10);
    feed_listing(&mut parser, &["Path = ../evil.txt", "Size = 1", ""]).unwrap_err();
    let mut parser = listing_parser(10);
    let error = feed_listing(&mut parser, &["Path = a.txt", "Size = abc", ""])
        .and_then(|()| parser.finish().map(|_| ()))
        .unwrap_err();
    assert!(error.to_string().contains("大小无效"), "{error:#}");
}

#[test]
fn listing_rejects_duplicate_and_excess_metadata() {
    let mut parser = listing_parser(10);
    let error = feed_listing(&mut parser, &["Path = a.txt", "Path = b.txt", ""]).unwrap_err();
    assert!(error.to_string().contains("重复字段"), "{error:#}");

    let mut parser = listing_parser(10);
    for index in 0..101 {
        let result = parser.feed(false, &format!("Key{index} = value"));
        if index == 100 {
            assert!(result.is_err(), "第 101 个元数据字段必须被拒绝");
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn listing_total_overflow_is_rejected() {
    let mut parser = listing_parser(10);
    let error = feed_listing(
        &mut parser,
        &[
            "Path = a.bin",
            &format!("Size = {}", u64::MAX),
            "",
            "Path = b.bin",
            "Size = 1",
            "",
        ],
    )
    .and_then(|()| parser.finish().map(|_| ()))
    .unwrap_err();
    assert!(error.to_string().contains("溢出"), "{error:#}");
}

#[test]
fn listing_registers_git_subtrees_and_ignores_stderr_lines() {
    let mut parser = listing_parser(10);
    parser.feed(true, "Path = ignored.txt").unwrap();
    feed_listing(
        &mut parser,
        &[
            "Path = .git/config",
            "Size = 1",
            "",
            "Path = project/.GIT/HEAD",
            "Size = 1",
            "",
            "Path = project/src/a.txt",
            "Size = 1",
            "",
        ],
    )
    .unwrap();
    let listing = parser.finish().unwrap();
    assert!(listing.git_subtrees.contains(""));
    assert!(listing.git_subtrees.contains(&fsutil::fold_rel("project")));
    assert!(!listing.git_subtrees.contains(".git"));
}

#[test]
fn listing_directory_attribute_path_counts_zero() {
    let mut parser = listing_parser(10);
    feed_listing(&mut parser, &["Path = d", "Attributes = D", "Size = 5", ""]).unwrap();
    let listing = parser.finish().unwrap();
    assert_eq!(listing.total, 0);
    assert!(listing.sizes_complete);
}

fn volume_parser(lines: &[&str]) -> VolumeHeaderParser<'static> {
    let mut parser = VolumeHeaderParser::new(Path::new("pack.zip"));
    for line in lines {
        parser.feed(false, line).unwrap();
    }
    parser
}

#[test]
fn volume_header_reads_first_block_only() {
    let info = volume_parser(&[
        "Type = rar",
        "--",
        "Type = zip",
        "Volumes = 3",
        "Multivolume = +",
        "----",
        "Volumes = 99",
        "Type = split",
    ])
    .finish()
    .unwrap();
    assert_eq!(info.kind, "zip");
    assert_eq!(info.count, 3);
}

#[test]
fn commented_zip_uses_engine_volumes_for_ratio_and_cleanup() {
    for multiline in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        fs::create_dir(&root).unwrap();
        let mut header = vec!["--", "Type = zip"];
        let comment = if multiline {
            header.extend(["Comment = ", "{", "}", "Volumes = 3", "----", "--", "}"]);
            "}\nVolumes = 3\n----\n--"
        } else {
            header.push("Comment = Volumes = 3");
            "Volumes = 3"
        };
        header.extend(["Multivolume = +", "Volume Index = 1", "Volumes = 2", "----------"]);
        let mut end = vec![0u8; 20];
        end[..4].copy_from_slice(b"PK\x05\x06");
        end[4] = 1;
        end.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        end.extend_from_slice(comment.as_bytes());
        fs::write(root.join("pack.zip"), &end).unwrap();
        fs::write(root.join("pack.z01"), [0u8; 64]).unwrap();
        fs::write(root.join("pack.z02"), b"unrelated").unwrap();
        let (fake, engine) = fake_harness();
        fake.register(
            "pack.zip",
            FakeArchive {
                header: header.into_iter().map(str::to_owned).collect(),
                ..fake_spec(&[("out.bin", 64)], &[("out.bin", &[1u8; 64])])
            },
        );
        let mut job = review_job(&root, &temp.path().join("state"), 1);
        assert!(engine.extract_one(&mut job, "pack.zip", 0).unwrap());
        assert_eq!(fs::read(root.join("out.bin")).unwrap(), [1u8; 64]);
        assert!(!root.join("pack.zip").exists());
        assert!(!root.join("pack.z01").exists());
        assert_eq!(fs::read(root.join("pack.z02")).unwrap(), b"unrelated");
    }
}

#[test]
fn volume_header_forged_comment_cannot_reenter() {
    let info = volume_parser(&[
        "--",
        "Type = rar",
        "Comment = forged",
        "Volumes = 9",
        "{",
        "Type = split",
        "Volumes = 7",
    ])
    .finish()
    .unwrap();
    assert_eq!(info.kind, "rar");
    assert_eq!(info.count, 1, "注释伪造的卷数不得扩大处置集合");
    assert!(!info.new_rar_names);
}

#[test]
fn volume_header_new_rar_names_and_defaults() {
    let info = volume_parser(&["--", "Characteristics = NewVolName other"])
        .finish()
        .unwrap();
    assert!(info.new_rar_names);
    assert_eq!(info.count, 1);
    let mut parser = VolumeHeaderParser::new(Path::new("pack.zip"));
    parser.feed(true, "--").unwrap();
    let info = parser.finish().unwrap();
    assert_eq!(info.kind, "");
    assert_eq!(info.count, 1);
}

#[test]
fn volume_header_rejects_multipart_without_count_and_bad_counts() {
    let error = volume_parser(&["--", "Volume Index = 2"])
        .finish()
        .err()
        .unwrap();
    assert!(error.to_string().contains("分卷数量"), "{error:#}");
    let mut parser = VolumeHeaderParser::new(Path::new("pack.zip"));
    parser.feed(false, "--").unwrap();
    let error = parser.feed(false, "Volumes = 0").unwrap_err();
    assert!(error.to_string().contains("不能为零"), "{error:#}");
    let mut parser = VolumeHeaderParser::new(Path::new("pack.zip"));
    parser.feed(false, "--").unwrap();
    let error = parser.feed(false, "Volumes = abc").unwrap_err();
    assert!(error.to_string().contains("分卷数量无效"), "{error:#}");
}

#[test]
fn decode_observer_records_duplicates_and_progress() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let job = review_job(&root, &temp.path().join("state"), 0);
    let mut observer = DecodeObserver::new();
    observer.feed(false, " 45%", &job, "pack.zip").unwrap();
    observer.feed(false, "- a.txt", &job, "pack.zip").unwrap();
    observer.feed(false, "- dir/", &job, "pack.zip").unwrap();
    observer.feed(false, "- a.txt", &job, "pack.zip").unwrap();
    observer
        .feed(false, "- f.bin <3>", &job, "pack.zip")
        .unwrap();
    assert_eq!(observer.engine_failure(), None);
    let renamed = observer.into_renamed();
    assert_eq!(renamed.len(), 1);
    let dup = renamed.values().next().unwrap();
    assert_eq!(dup.staged, "a_1.txt");
    assert_eq!(dup.original, "a.txt");
    assert_eq!(dup.occurrence, 1);
    assert_eq!(dup.order, 1);
}

#[test]
fn decode_observer_classifies_engine_failures_first_match_sticks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let job = review_job(&root, &temp.path().join("state"), 0);
    let cases: &[(&str, Option<&str>)] = &[
        ("ERROR: Unsupported Method", Some("unsupported_method")),
        (
            "Wrong password for file",
            Some("encrypted_or_wrong_password"),
        ),
        (
            "Data Error in encrypted file x",
            Some("encrypted_or_wrong_password"),
        ),
        ("CRC Failed in file", Some("integrity_error")),
        ("Data Error in compressed file", Some("integrity_error")),
        (
            "Can not open the file as archive",
            Some("invalid_or_unsupported_archive"),
        ),
        ("Unexpected end of archive", Some("truncated_archive")),
        ("totally unknown stderr", None),
    ];
    for (line, expected) in cases {
        let mut observer = DecodeObserver::new();
        observer.feed(true, line, &job, "pack.zip").unwrap();
        assert_eq!(observer.engine_failure(), *expected, "{line}");
    }
    let mut observer = DecodeObserver::new();
    observer.feed(true, "CRC Failed", &job, "pack.zip").unwrap();
    observer
        .feed(true, "Unsupported Method", &job, "pack.zip")
        .unwrap();
    assert_eq!(observer.engine_failure(), Some("integrity_error"));
    // 标准输出上的同形文本不参与失败分类。
    let mut observer = DecodeObserver::new();
    observer
        .feed(false, "CRC Failed", &job, "pack.zip")
        .unwrap();
    assert_eq!(observer.engine_failure(), None);
}

#[cfg(windows)]
#[test]
fn decode_observer_surfaces_engine_space_block_as_stop() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let job = review_job(&root, &temp.path().join("state"), 0);
    let messages = engine_space_messages();
    let mut observer = DecodeObserver::new();
    observer
        .feed(true, "System ERROR:", &job, "pack.zip")
        .unwrap();
    let error = observer
        .feed(true, &messages[0].1, &job, "pack.zip")
        .unwrap_err();
    assert!(stops_extraction(&error), "{error:#}");
}

#[test]
fn verify_renamed_members_checks_staged_files() {
    let temp = tempfile::tempdir().unwrap();
    let stage = temp.path().join("content");
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("a_1.txt"), b"payload").unwrap();
    fs::create_dir(stage.join("adir")).unwrap();
    let renamed = |staged: &str| {
        HashMap::from([(
            staged.to_string(),
            DecodedFileName {
                staged: staged.to_string(),
                original: "a.txt".to_string(),
                occurrence: 1,
                order: 0,
            },
        )])
    };
    let control = Control::default();
    verify_renamed_members(&stage, &renamed("a_1.txt"), &control).unwrap();
    assert!(verify_renamed_members(&stage, &renamed("missing.txt"), &control).is_err());
    assert!(verify_renamed_members(&stage, &renamed("adir"), &control).is_err());
}

#[test]
fn check_decode_reserve_stops_when_below_threshold() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let mut job = review_job(&root, &temp.path().join("state"), 0);
    check_decode_reserve(&job).unwrap();
    job.config.reserve_bytes = u64::MAX;
    let error = check_decode_reserve(&job).unwrap_err();
    assert!(stops_extraction(&error), "{error:#}");
}

#[test]
fn with_executable_requires_an_existing_file() {
    let temp = tempfile::tempdir().unwrap();
    let engine_path = temp.path().join("fake-engine.bin");
    fs::write(&engine_path, b"not a real engine").unwrap();
    let engine = SevenZip::with_executable(&engine_path).unwrap();
    assert_eq!(
        engine.executable,
        fs::canonicalize(&engine_path).unwrap(),
        "显式注入路径必须规范化后保存，且不得从 PATH 猜测"
    );
    let missing = temp.path().join("nope.bin");
    let error = SevenZip::with_executable(&missing).err().unwrap();
    assert!(
        format!("{error:#}").contains("指定的测试解压引擎不存在"),
        "{error:#}"
    );
}

#[test]
fn staged_files_defers_renamed_members_and_honours_cancellation() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("dup_1.txt"), b"second").unwrap();
    fs::write(temp.path().join("plain.txt"), b"plain").unwrap();
    fs::write(temp.path().join("dup.txt"), b"first").unwrap();
    let mut names = DecoderNames::default();
    names.record("dup.txt").unwrap();
    names.record("dup.txt").unwrap();
    let control = Control::default();
    let rels: Vec<String> = staged_files(temp.path(), &names.renamed, &control)
        .map(|entry| entry.unwrap().1)
        .collect();
    assert_eq!(rels.len(), 3);
    assert_eq!(
        rels.last().unwrap(),
        "dup_1.txt",
        "改名成员必须在原名成员之后合入"
    );

    control.cancel();
    let first = staged_files(temp.path(), &names.renamed, &control)
        .next()
        .unwrap();
    assert!(first.is_err(), "取消后暂存遍历必须立即报错而不是继续合入");
}
