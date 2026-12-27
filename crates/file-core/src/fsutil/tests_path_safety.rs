//! 路径边界、保留名和文件操作安全。
//! 全部只用 tempfile 临时目录，不访问注册表、网络、子进程或真实用户目录；
//! 平台专属分支（Unix 符号链接、Windows 受保护目录）就地 cfg 门禁。

use super::*;
use proptest::{collection, prelude::*};
use std::fs;
use std::path::{Component, Path, PathBuf};

// ---------- validate_component / safe_relative（迁移 property + config_paths） ----------

/// 关闭失败持久化：默认会在源码旁写 proptest-regressions 文件；失败用例由
/// panic 消息里的 minimal failing input 直接给出，无需落盘重放。
fn proptest_config() -> ProptestConfig {
    let mut config = ProptestConfig::with_cases(256);
    config.failure_persistence = None;
    config
}

fn any_string() -> impl Strategy<Value = String> {
    collection::vec(any::<char>(), 0..24).prop_map(|chars| chars.into_iter().collect())
}
fn any_path_like() -> impl Strategy<Value = String> {
    (
        collection::vec(any_string(), 1..5),
        collection::vec(any::<bool>(), 5),
    )
        .prop_map(|(parts, backslash)| {
            let mut raw = String::new();
            for (index, part) in parts.iter().enumerate() {
                if index > 0 {
                    raw.push(if backslash[index - 1] { '\\' } else { '/' });
                }
                raw.push_str(part);
            }
            raw
        })
}

proptest! {
    #![proptest_config(proptest_config())]

    /// 通过校验的相对路径绝不逃逸根目录：相对、无 `..`/`.`/盘符/根组件，
    /// 且每个输出段自身仍能通过组件校验。覆盖 S-01 / 附录 B。
    #[test]
    fn safe_relative_output_never_escapes_root(raw in any_path_like()) {
        if let Ok(path) = safe_relative(&raw) {
            prop_assert!(!path.is_absolute(), "输出必须是相对路径：{:?} -> {:?}", raw, path);
            prop_assert!(!path.as_os_str().is_empty(), "输出不得为空：{:?}", raw);
            for component in path.components() {
                prop_assert!(matches!(component, Component::Normal(_)),
                    "不得出现 .. / . / 盘符 / 根组件：{:?} -> {:?}", raw, path);
                let text = component.as_os_str().to_string_lossy();
                prop_assert!(validate_component(&text).is_ok(),
                    "输出段 {:?} 未被组件校验拒绝（源输入 {:?}）", text, raw);
            }
        }
    }

    /// 绝对路径（任一斜杠开头）与显式 `..` 段必须被拒绝，无论正反斜杠。
    #[test]
    fn safe_relative_rejects_absolute_and_parent_segments(
        segments in collection::vec(any_string(), 0..4),
        backslash in any::<bool>(),
    ) {
        let separator = if backslash { '\\' } else { '/' };
        let body = segments.join(&separator.to_string());
        let absolute = format!("{separator}{body}");
        prop_assert!(safe_relative(&absolute).is_err(), "绝对路径必须拒绝：{:?}", absolute);
        let dotted = format!("a{separator}..{separator}b");
        prop_assert!(safe_relative(&dotted).is_err(), ".. 段必须拒绝：{:?}", dotted);
    }

    /// 通过校验的组件必然满足 Windows 兼容不变式。
    #[test]
    fn validate_component_ok_implies_windows_safe(s in any_string()) {
        if validate_component(&s).is_ok() {
            prop_assert!(!s.is_empty() && s != "." && s != "..", "{:?}", s);
            let last = s.chars().last().unwrap();
            prop_assert!(last != '.' && last != ' ', "尾随 ASCII 点/空格必须已被拒绝：{:?}", s);
            prop_assert!(!s.chars().any(|c| c <= '\u{1f}' || "<>:\"/\\|?*".contains(c)), "{:?}", s);
            let stem = s.split('.').next().unwrap().to_uppercase();
            prop_assert!(!["CON", "PRN", "AUX", "NUL", "CLOCK$"].contains(&stem.as_str()), "{:?}", s);
            let com_lpt = stem.starts_with("COM") || stem.starts_with("LPT");
            prop_assert!(!com_lpt || stem.chars().count() != 4
                || !stem.chars().last().is_some_and(|c| "123456789¹²³".contains(c)), "{:?}", s);
            prop_assert!(s.encode_utf16().count() <= 255, "{:?}", s);
        }
    }

    /// 尾随 ASCII 点/空格、Windows 非法字符、C0 控制字符必须拒绝；
    /// 非 ASCII 合法 Unicode 空白与 DEL/C1 不在禁字符范围内。
    #[test]
    fn validate_component_rejects_trailing_and_injected_chars(
        s in any_string(),
        trailer in proptest::sample::select(vec!['.', ' ', '\t']),
        bad in proptest::sample::select(vec!['<', '>', ':', '"', '/', '\\', '|', '?', '*', '\u{0}', '\u{7}']),
        position in any::<usize>(),
    ) {
        prop_assert!(validate_component(&format!("{s}{trailer}")).is_err(), "尾随 {:?}", trailer);
        let mut injected = s.clone();
        let byte_index = s.char_indices().nth(position % (s.chars().count() + 1)).map_or(s.len(), |(b, _)| b);
        injected.insert(byte_index, bad);
        prop_assert!(validate_component(&injected).is_err(), "注入 {:?}", bad);
        for character in ['\u{a0}', '\u{3000}'] {
            let name = format!("a{character}");
            prop_assert!(validate_component(&name).is_ok(), "合法尾随 Unicode 空白 {:?}", character);
        }
        for character in ['\u{7f}', '\u{80}', '\u{85}', '\u{9f}'] {
            let name = format!("a{character}b");
            prop_assert!(validate_component(&name).is_ok(), "合法字符 {:?}", character);
            prop_assert_eq!(crate::rules::legalize_derived(&name), name);
        }
        for codepoint in 0u8..=31 {
            let name = format!("a{}b", char::from(codepoint));
            prop_assert!(validate_component(&name).is_err(), "禁止 C0 {:?}", codepoint);
            prop_assert_eq!(crate::rules::legalize_derived(&name), "a_b");
        }
    }

    /// 官方保留设备名边界：COM0/LPT0 不是保留名；COM1-9 / LPT1-9（含上标变体）是。
    #[test]
    fn reserved_device_name_boundary(digit in 0u8..10, base_is_com in any::<bool>()) {
        let name = format!("{}{digit}", if base_is_com { "com" } else { "lpt" });
        let expect_err = digit >= 1;
        prop_assert_eq!(validate_component(&name).is_err(), expect_err, "{:?}", name);
        let with_ext = format!("{name}.txt");
        prop_assert_eq!(validate_component(&with_ext).is_err(), expect_err, "{}", with_ext);
        for superscript in ["¹", "²", "³"] {
            let com = format!("com{superscript}");
            let lpt = format!("lpt{superscript}");
            prop_assert!(validate_component(&com).is_err(), "{}", com);
            prop_assert!(validate_component(&lpt).is_err(), "{}", lpt);
        }
    }
}

#[test]
fn unsafe_relative_paths_rejected() {
    for value in [
        "../x",
        "x/../../outside",
        "C:/x",
        "/etc/passwd",
        r"\\server\share\x",
        "file:stream",
        "CON.txt",
        "a/NUL",
        "x. ",
        "a\n.txt",
        "",
        ".",
        "..",
        "a/",
        "/",
        "\\",
    ] {
        // "a/" 的段校验通过但结尾斜杠产生空段被跳过 => "a" 合法，不在此列外单独处理。
        if value == "a/" {
            assert_eq!(safe_relative(value).unwrap(), PathBuf::from("a"));
            continue;
        }
        assert!(safe_relative(value).is_err(), "{value:?}");
    }
    for value in ["x/../../outside", "a/./../../b", "..\\x"] {
        assert!(safe_relative(value).is_err(), "{value:?}");
    }
}

#[test]
fn legal_relative_and_unicode_paths_accepted_without_rewriting() {
    assert_eq!(
        safe_relative("./报告/a.pdf").unwrap(),
        PathBuf::from("报告/a.pdf")
    );
    assert_eq!(
        safe_relative(r"资料\图片.png").unwrap(),
        PathBuf::from("资料/图片.png")
    );
    assert_eq!(safe_relative("a//b").unwrap(), PathBuf::from("a/b"));
    assert_eq!(safe_relative("a/./b").unwrap(), PathBuf::from("a/b"));
    for name in ["a\u{3000}", "a\u{a0}", "a b"] {
        assert!(validate_component(name).is_ok(), "{name:?}");
        let relative = format!("parent/{name}");
        assert_eq!(
            safe_relative(&relative).unwrap(),
            PathBuf::from(&relative),
            "路径校验不得暗中规范化合法原名"
        );
    }
    for name in ["a.", "a ", "a\t"] {
        assert!(validate_component(name).is_err(), "{name:?}");
    }
}

#[test]
fn windows_reserved_names_rejected_but_boundary_names_accepted() {
    for s in [
        "con",
        "CON.txt",
        "prn",
        "aux.jpg",
        "nul",
        "clock$",
        "COM1",
        "LPT9.txt",
        "COM¹.txt",
    ] {
        assert!(validate_component(s).is_err(), "{s}");
    }
    for s in [
        "COM10.txt",
        "COM0.txt",
        "LPT0",
        "console.txt",
        "combo",
        "com",
        "lptx",
    ] {
        assert!(validate_component(s).is_ok(), "{s}");
    }
    assert!(validate_component("").is_err());
    assert!(validate_component(".").is_err());
    assert!(validate_component("..").is_err());
    assert!(validate_component(&"a".repeat(255)).is_ok());
    assert!(validate_component(&"a".repeat(256)).is_err());
    // 非 BMP 字符按 2 个 UTF-16 单元计数：128 个恰好满 256 上限外拒绝，127 个合法。
    assert!(validate_component(&"😀".repeat(127)).is_ok());
    assert!(validate_component(&"😀".repeat(128)).is_err());
}

// ---------- path_string / relative_string / safe_join ----------

#[test]
fn relative_string_stays_inside_root_and_normalizes_separators() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert_eq!(relative_string(root, root).unwrap(), "");
    let nested = root.join("sub").join("文件.txt");
    assert_eq!(relative_string(root, &nested).unwrap(), "sub/文件.txt");
    let outside = temp.path().parent().unwrap().join("elsewhere.txt");
    assert!(relative_string(root, &outside).is_err());
    assert_eq!(path_string(Path::new("plain/name")).unwrap(), "plain/name");
}

#[cfg(unix)]
#[test]
fn path_string_rejects_non_utf8() {
    use std::os::unix::ffi::OsStringExt;
    let bad = PathBuf::from(std::ffi::OsString::from_vec(vec![0xff, 0xfe]));
    assert!(path_string(&bad).is_err());
}

#[test]
fn safe_join_accepts_plain_missing_and_rejects_escape() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("sub")).unwrap();
    assert_eq!(safe_join(root, "sub").unwrap(), root.join("sub"));
    // 尚不存在的末段是正常落盘前状态：NotFound 允许，由后续创建处理。
    assert_eq!(
        safe_join(root, "sub/new.txt").unwrap(),
        root.join("sub").join("new.txt")
    );
    for rel in [
        "../outside",
        "/abs",
        r"C:\abs",
        "a/../../b",
        "",
        ".",
        "CON.txt",
        "a/b.",
    ] {
        assert!(safe_join(root, rel).is_err(), "{rel:?}");
    }
}

#[cfg(unix)]
#[test]
fn safe_join_and_ensure_plain_entry_reject_symlink_traversal() {
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("a.txt"), b"a").unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    assert!(safe_join(&root, "link/a.txt").is_err(), "不得穿越符号链接");
    assert!(ensure_plain_entry(&root.join("link")).is_err());
    assert!(ensure_plain_entry(&root.join("link").join("a.txt")).is_err());
    // 盘上内容不得被触碰。
    assert_eq!(fs::read(outside.join("a.txt")).unwrap(), b"a");
}

#[test]
fn ensure_plain_entry_accepts_plain_and_missing_suffixes() {
    let temp = tempfile::tempdir().unwrap();
    let plain = temp.path().join("plain");
    fs::create_dir(&plain).unwrap();
    assert!(ensure_plain_entry(&plain).is_ok());
    assert!(ensure_plain_entry(&plain.join("not-yet-created")).is_ok());
    assert!(ensure_plain_entry(Path::new("/")).is_ok());
}

// ---------- ensure_parent / ensure_dir ----------

#[test]
fn ensure_parent_creates_chain_once_and_owns_only_new_parent() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let target = root.join("sub/deep/file.txt");
    assert!(ensure_parent(&root, &target).unwrap(), "首次创建直接父目录");
    assert!(root.join("sub/deep").is_dir());
    assert!(
        !ensure_parent(&root, &target).unwrap(),
        "既有目录不授予删除所有权"
    );
    let outside = temp.path().join("outside/file.txt");
    assert!(ensure_parent(&root, &outside).is_err(), "根外目标必须拒绝");
}

#[test]
fn ensure_dir_creates_directory_chain_and_rejects_outside_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    assert!(ensure_dir(&root, &root).is_ok(), "根自身无需创建");
    let nested = root.join("a/b/c");
    ensure_dir(&root, &nested).unwrap();
    assert!(nested.is_dir());
    ensure_dir(&root, &nested).unwrap();
    let outside = temp.path().join("elsewhere/sub");
    assert!(ensure_dir(&root, &outside).is_err());
    assert!(!outside.exists());
    let blocker = root.join("blocker");
    fs::write(&blocker, b"file").unwrap();
    assert!(
        ensure_dir(&root, &blocker).is_err(),
        "已存在普通文件不得当作目录"
    );
}

// ---------- unique_target / suffixed_candidate / split ----------

#[test]
fn unique_target_preserves_compound_extension_and_existing_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let original = root.join("资料.tar.gz");
    let first = root.join("资料 (1).tar.gz");
    fs::write(&original, b"original").unwrap();
    fs::write(&first, b"first").unwrap();
    let target = unique_target(root, &original).unwrap();
    assert_eq!(target.file_name().unwrap(), "资料 (2).tar.gz");
    assert_eq!(fs::read(&original).unwrap(), b"original");
    assert_eq!(fs::read(&first).unwrap(), b"first");
}

#[test]
fn unique_target_preserves_unicode_whitespace_in_extension() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for whitespace in ['\u{00a0}', '\u{2003}', '\u{3000}'] {
        let name = format!("资料.txt{whitespace}");
        validate_component(&name).unwrap();
        let original = root.join(&name);
        fs::write(&original, b"existing").unwrap();
        let target = unique_target(root, &original).unwrap();
        assert_eq!(
            target.file_name().unwrap().to_str().unwrap(),
            format!("资料 (1).txt{whitespace}"),
            "只允许修改主体，扩展名必须逐字符保留"
        );
        assert_eq!(fs::read(&original).unwrap(), b"existing");
    }
}

#[test]
fn unique_target_truncates_long_stem_to_component_limit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let stem = "a".repeat(251);
    let p = root.join(format!("{stem}.txt"));
    fs::write(&p, b"a").unwrap();
    let q = unique_target(root, &p).unwrap();
    let name = q.file_name().unwrap().to_str().unwrap().to_string();
    assert!(name.encode_utf16().count() <= 255, "{name}");
    assert!(name.ends_with(" (1).txt"), "{name}");
    assert_ne!(q, p);
    let vol = root.join("包.7z.001");
    fs::write(&vol, b"v").unwrap();
    assert_eq!(
        unique_target(root, &vol).unwrap().file_name().unwrap(),
        "包 (1).7z.001"
    );
}

#[test]
fn unique_target_errors_when_extension_cannot_take_suffix() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let long_ext = "x".repeat(251);
    let p = root.join(format!("a.{long_ext}"));
    fs::write(&p, b"a").unwrap();
    assert!(unique_target(root, &p).is_err());
    assert!(p.exists(), "分配失败不得改动原文件");
    let ok = root.join("a.txt");
    fs::write(&ok, b"a").unwrap();
    assert!(unique_target(root, &ok).is_ok());
}

#[test]
fn unique_target_rejects_requested_path_outside_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let other = temp.path().join("other");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&other).unwrap();
    let requested = other.join("a.txt");
    fs::write(&requested, b"a").unwrap();
    assert!(unique_target(&root, &requested).is_err());
    assert_eq!(fs::read(&requested).unwrap(), b"a");
}

#[test]
fn suffixed_candidate_truncates_without_splitting_surrogate_pairs() {
    let stem = "😀".repeat(200);
    let candidate = suffixed_candidate(&stem, ".txt", 1);
    assert!(candidate.encode_utf16().count() <= 255);
    assert!(candidate.ends_with(" (1).txt"));
    assert!(validate_component(&candidate).is_ok(), "{candidate}");
    // 超长扩展名被截断且剥掉尾部 ASCII 点/空格，结果仍是合法组件。
    let long_ext = format!(".{}", "e".repeat(300));
    let candidate = suffixed_candidate("a", &long_ext, 12);
    assert!(candidate.encode_utf16().count() <= 255);
    assert!(candidate.starts_with("a (12)"));
    assert!(validate_component(&candidate).is_ok(), "{candidate}");
}

#[test]
fn numbered_volume_digits_boundaries() {
    for digits in ["001", "000", "123", "999", "1000", "18446744073709551616"] {
        assert!(is_numbered_volume_digits(digits), "{digits}");
    }
    for digits in ["", "1", "01", "0010", "0100", "0001", "12a", "１２３"] {
        assert!(!is_numbered_volume_digits(digits), "{digits}");
    }
}

#[test]
fn split_compound_name_dotfiles_and_trailing_dot() {
    assert_eq!(split_compound_name(".gitignore"), (".gitignore", ""));
    assert_eq!(split_compound_name(".tar.gz"), (".tar", ".gz"));
    assert_eq!(split_compound_name("a.tar.Z"), ("a", ".tar.Z"));
    assert_eq!(split_compound_name("a.TAR.GZ"), ("a", ".TAR.GZ"));
    assert_eq!(split_compound_name("a.gz"), ("a", ".gz"));
}

// ---------- rename / move / snapshot ----------

#[test]
fn rename_never_overwrites_and_preserves_both_files_on_error() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a.txt");
    let b = temp.path().join("b.txt");
    fs::write(&a, b"A").unwrap();
    fs::write(&b, b"B").unwrap();
    assert!(rename_noreplace(&a, &b).is_err());
    assert_eq!(fs::read(&a).unwrap(), b"A");
    assert_eq!(fs::read(&b).unwrap(), b"B");
    let c = temp.path().join("c.txt");
    rename_noreplace(&a, &c).unwrap();
    assert!(!a.exists());
    assert_eq!(fs::read(&c).unwrap(), b"A");
    let missing_dir_target = temp.path().join("missing-dir/c.txt");
    assert!(rename_noreplace(&c, &missing_dir_target).is_err());
    assert_eq!(fs::read(&c).unwrap(), b"A", "失败不得丢失源文件");
}

#[test]
fn move_file_preserving_times_refuses_existing_target() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("src.txt");
    let target = temp.path().join("dst.txt");
    fs::write(&source, b"source").unwrap();
    fs::write(&target, b"target").unwrap();
    assert!(move_file_preserving_times(&source, &target).is_err());
    assert_eq!(fs::read(&source).unwrap(), b"source");
    assert_eq!(fs::read(&target).unwrap(), b"target");
    let fresh = temp.path().join("fresh.txt");
    move_file_preserving_times(&source, &fresh).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&fresh).unwrap(), b"source");
}

fn cross_volume_rename(_: &Path, _: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    let code = 17; // ERROR_NOT_SAME_DEVICE
    #[cfg(unix)]
    let code = libc::EXDEV;
    Err(std::io::Error::from_raw_os_error(code).into())
}

#[test]
fn cross_volume_move_preserves_times_and_never_overwrites() {
    use super::moveops::move_file_with_rename;
    use std::time::{Duration, UNIX_EPOCH};

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let occupied = temp.path().join("occupied");
    let target = temp.path().join("new");
    fs::write(&source, b"payload").unwrap();
    fs::write(&occupied, b"user").unwrap();
    let modified = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    #[cfg(windows)]
    let created = UNIX_EPOCH + Duration::from_secs(900_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    #[cfg(windows)]
    set_created_time(&source, created).unwrap();

    let err = move_file_with_rename(&source, &occupied, cross_volume_rename).unwrap_err();
    assert!(err.to_string().contains("不覆盖既有文件"));
    assert_eq!(fs::read(&source).unwrap(), b"payload");
    assert_eq!(fs::read(&occupied).unwrap(), b"user");
    let unavailable = temp.path().join("missing-parent/target");
    let err = move_file_with_rename(&source, &unavailable, cross_volume_rename).unwrap_err();
    assert!(err.to_string().contains("源文件已保留"));
    assert_eq!(fs::read(&source).unwrap(), b"payload");
    move_file_with_rename(&source, &target, cross_volume_rename).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&target).unwrap(), b"payload");
    let metadata = fs::metadata(&target).unwrap();
    assert_eq!(metadata.modified().unwrap(), modified);
    #[cfg(windows)]
    assert_eq!(metadata.created().unwrap(), created);
}

#[cfg(windows)]
#[test]
fn cross_volume_move_retains_both_copies_when_source_cannot_be_deleted() {
    use super::moveops::move_file_with_rename;
    use std::{
        os::windows::fs::OpenOptionsExt as _,
        time::{Duration, UNIX_EPOCH},
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    fs::write(&source, b"payload").unwrap();
    let modified = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let handle = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&source)
        .unwrap();
    let err = move_file_with_rename(&source, &target, cross_volume_rename).unwrap_err();
    assert!(err.to_string().contains("两份均保留"), "{err:#}");
    drop(handle);
    assert_eq!(fs::read(&source).unwrap(), b"payload");
    assert_eq!(fs::read(&target).unwrap(), b"payload");
    assert_eq!(
        fs::metadata(&target).unwrap().modified().unwrap(),
        modified,
        "删除源文件失败时，已保留的目标副本仍应具有原修改时间"
    );
}

#[test]
fn snapshot_reads_plain_file_and_rejects_directory_and_missing() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("f.txt");
    fs::write(&file, b"12345").unwrap();
    let snap = snapshot(&file).unwrap();
    assert_eq!(snap.size, 5);
    assert!(snap.links >= 1);
    assert!(!snap.identity.is_empty());
    let meta = fs::symlink_metadata(&file).unwrap();
    assert_eq!(snapshot_with(&file, &meta).unwrap().size, 5);
    assert!(snapshot(temp.path()).is_err(), "目录不是普通文件");
    assert!(snapshot(&temp.path().join("missing")).is_err());
}

#[test]
fn hardlinked_files_share_snapshot_identity() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a.txt");
    let b = temp.path().join("b.txt");
    fs::write(&a, b"payload").unwrap();
    fs::hard_link(&a, &b).unwrap();
    let left = snapshot(&a).unwrap();
    let right = snapshot(&b).unwrap();
    assert_eq!(left.identity, right.identity);
    assert!(left.links >= 2 && right.links >= 2);
}

#[cfg(unix)]
#[test]
fn snapshot_rejects_symlink_instead_of_following_it() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real.txt");
    fs::write(&real, b"real").unwrap();
    let link = temp.path().join("link.txt");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(snapshot(&link).is_err());
    assert_eq!(fs::read(&real).unwrap(), b"real");
}

// ---------- git boundaries ----------

#[test]
fn git_marker_name_is_case_insensitive_and_direct_only() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert!(!is_git_root(root).unwrap());
    fs::write(root.join(".GIT"), b"gitdir: elsewhere").unwrap();
    assert!(is_git_root(root).unwrap(), ".GIT 文件同样是边界");
    let nested = root.join("sub/inner");
    fs::create_dir_all(&nested).unwrap();
    assert!(
        !is_git_root(&nested).unwrap(),
        "只看直接目录项，深层 .git 不算本级根"
    );
    assert!(!is_git_root(&root.join("missing")).unwrap());
    let file = root.join("plain.txt");
    fs::write(&file, b"x").unwrap();
    assert!(!is_git_root(&file).unwrap());
}

#[test]
fn root_inside_git_project_checks_ancestors_not_self() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let deep = repo.join("src/main");
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir(repo.join(".git")).unwrap();
    assert!(
        root_inside_git_project(&deep).is_err(),
        "祖先含 .git 必须拒绝"
    );
    assert!(
        root_inside_git_project(&repo).is_ok(),
        "根自身即仓库根由调用方按根判定处理，这里只查祖先"
    );
    let plain = temp.path().join("plain/sub");
    fs::create_dir_all(&plain).unwrap();
    assert!(root_inside_git_project(&plain).is_ok());
}

// ---------- normalize_root_with / protected ----------

#[test]
fn normalize_root_with_rejects_file_and_missing_and_prunes_only_protected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let win = root.join("Windows");
    fs::create_dir_all(win.join("System32")).unwrap();
    let win = fs::canonicalize(&win).unwrap();
    let file = root.join("a.txt");
    fs::write(&file, b"a").unwrap();
    assert!(
        normalize_root_with(&file, None).is_err(),
        "普通文件不能作根"
    );
    assert!(normalize_root_with(&root.join("missing"), None).is_err());
    // 与受保护目录无关的同层兄弟目录（如 Program Files）不属于扩大拒绝范围。
    let sibling = root.join("Program Files");
    fs::create_dir(&sibling).unwrap();
    let (got, prune) = normalize_root_with(&sibling, Some(&win)).unwrap();
    assert_eq!(got, fs::canonicalize(&sibling).unwrap());
    assert!(prune.is_none());
    // 根是受保护目录的严格上层：放行并返回整树剪枝子树；上溯两层同样成立。
    let (got, prune) = normalize_root_with(&root, Some(&win)).unwrap();
    assert_eq!(got, fs::canonicalize(&root).unwrap());
    assert_eq!(prune.as_deref(), Some(win.as_path()));
    assert!(normalize_root_with(&win.join("System32"), Some(&win)).is_err());
    assert!(normalize_root_with(&win, Some(&win)).is_err());
}

#[cfg(not(windows))]
#[test]
fn normalize_root_rejects_filesystem_root() {
    assert!(normalize_root_with(Path::new("/"), None).is_err());
}

#[cfg(windows)]
#[test]
fn protected_root_comes_from_os_not_environment() {
    // 不改写环境变量：直接问操作系统。受保护目录本身必须被拒绝，
    // 其盘根不属于 S-05 授权的扩大拒绝范围（非 Windows 系统目录子树）。
    let protected = protected_root().unwrap();
    assert!(protected.is_dir());
    let error = normalize_root(&protected).expect_err("真实系统目录必须被拒绝");
    assert!(
        format!("{error:#}").contains("Windows 系统目录"),
        "{error:#}"
    );
    let volume_root = protected.ancestors().last().unwrap().to_path_buf();
    let (got, prune) = normalize_root_with(&volume_root, Some(&protected)).unwrap();
    assert_eq!(got, fs::canonicalize(&volume_root).unwrap());
    assert_eq!(prune.as_deref(), Some(protected.as_path()));
}

// ---------- fold_rel / is_link ----------

#[test]
fn fold_rel_identity_on_non_windows_and_case_folds_on_windows() {
    #[cfg(windows)]
    {
        assert_eq!(fold_rel("AbC.txt"), fold_rel("aBc.TXT"));
        assert_ne!(fold_rel("a.txt"), fold_rel("b.txt"));
    }
    #[cfg(not(windows))]
    {
        assert_eq!(fold_rel("AbC.txt"), "AbC.txt");
    }
}

#[test]
fn is_link_distinguishes_plain_file_and_directory() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("f.txt");
    fs::write(&file, b"x").unwrap();
    assert!(!is_link(&fs::symlink_metadata(&file).unwrap()));
    assert!(!is_link(&fs::symlink_metadata(temp.path()).unwrap()));
}

#[cfg(unix)]
#[test]
fn is_link_detects_symlink_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real.txt");
    fs::write(&real, b"x").unwrap();
    let link = temp.path().join("link.txt");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(is_link(&fs::symlink_metadata(&link).unwrap()));
    assert!(!is_link(&fs::symlink_metadata(&real).unwrap()));
}

// ---------- RootGuard ----------

#[test]
fn root_guard_excludes_second_holder_and_releases_on_drop() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let guard = RootGuard::acquire(&state).unwrap();
    assert!(state.join("organizer.lock").is_file());
    assert!(
        RootGuard::acquire(&state).is_err(),
        "同一状态目录同时只能持有一个任务锁"
    );
    drop(guard);
    let _again = RootGuard::acquire(&state).unwrap();
}

// ---------- extraction workspace via public fsutil surface ----------

// 名字与 OWNER 都齐备但 content 为符号链接时，识别必须报错拒绝进入，
// 不得跟随链接读取（Windows 无特权构造符号链接的路径由根级 junction 用例覆盖）。
#[cfg(unix)]
#[test]
fn workspace_detection_rejects_link_content_without_touching_owner() {
    let temp = tempfile::tempdir().unwrap();
    let owner = "11111111-1111-4111-8111-111111111111";
    let workspace = temp.path().join(".jchtools-work").join(owner);
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("OWNER"), owner).unwrap();
    let elsewhere = temp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, workspace.join("content")).unwrap();
    assert!(is_extraction_workspace(&workspace).is_err());
    assert_eq!(fs::read(workspace.join("OWNER")).unwrap(), owner.as_bytes());
}
