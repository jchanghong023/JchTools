use super::{merge_to, set_created};
use crate::md_tools::{
    merge_markdown_with_events, natural_cmp, same_file_path, scan_markdown, sort_rows, MergeEntry,
};
use jchtools_file_core::control::Control;
use std::{
    cmp::Ordering,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

// 覆盖 M-02（不递归：只处理直属 *.md；扩展名不区分大小写）
#[test]
fn scan_nonrecursive_takes_only_top_level_markdown() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.md"), "# A").unwrap();
    fs::write(root.join("b.MD"), "# B").unwrap();
    fs::write(root.join("c.txt"), "not md").unwrap();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub").join("d.md"), "# D").unwrap();
    let output = root.join("out").join("merged.md");
    let stats = merge_to(root, false, &output);
    assert_eq!(
        stats.files, 2,
        "非递归只合并直属 md（含大写 .MD），不含子目录"
    );
    let text = fs::read_to_string(&output).unwrap();
    assert!(text.contains("# a.md") && text.contains("# b.MD"), "{text}");
    assert!(
        !text.contains("# d.md"),
        "子目录文件不得进入非递归合并：{text}"
    );
    assert!(!text.contains("# c.txt"), "非 md 文件不得进入合并：{text}");
}

// 覆盖 M-02（递归：处理目录及全部子目录）
#[test]
fn scan_recursive_includes_subdirectories() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.md"), "# A").unwrap();
    fs::create_dir_all(root.join("x").join("y")).unwrap();
    fs::write(root.join("x").join("y").join("b.md"), "# B").unwrap();
    let output = root.join("merged.md");
    let stats = merge_to(root, true, &output);
    assert_eq!(stats.files, 2);
    let text = fs::read_to_string(&output).unwrap();
    assert!(text.contains("# a.md") && text.contains("# b.md"), "{text}");
}

// 名为 *.md 的目录本身不是输入文件，但其内文件递归时按相对路径纳入。
#[test]
fn scan_treats_md_named_directory_as_container_not_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("dir.md")).unwrap();
    fs::write(root.join("dir.md").join("inner.md"), "inner").unwrap();
    fs::write(root.join("top.md"), "top").unwrap();

    let flat = scan_markdown(root, false, None, &Control::default()).unwrap();
    assert_eq!(
        flat.iter().map(|e| e.rel.as_str()).collect::<Vec<_>>(),
        ["top.md"],
        "非递归时 .md 目录与目录内文件都不纳入"
    );
    let deep = scan_markdown(root, true, None, &Control::default()).unwrap();
    assert_eq!(
        deep.iter().map(|e| e.rel.as_str()).collect::<Vec<_>>(),
        ["dir.md/inner.md", "top.md"],
        "递归时目录内文件按相对路径纳入，排序由创建时间/相对路径决定"
    );
}

// 不是 Markdown 的扩展名（含无扩展名、.markdown、裸 .md 文件名）不纳入；隐藏 .md 文件纳入。
#[test]
fn scan_only_takes_md_extension_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a.markdown", "noext", ".md", "b.md.bak"] {
        fs::write(root.join(name), "x").unwrap();
    }
    fs::write(root.join("real.md"), "x").unwrap();
    fs::write(root.join(".hidden.md"), "x").unwrap();
    let entries = scan_markdown(root, true, None, &Control::default()).unwrap();
    let mut rels: Vec<&str> = entries.iter().map(|e| e.rel.as_str()).collect();
    rels.sort_unstable();
    assert_eq!(rels, [".hidden.md", "real.md"]);
}

// 覆盖 M-03（创建时间早→晚；相同时相对路径自然排序，2.md 在 10.md 前）
#[test]
fn merge_orders_by_creation_time_then_natural_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("10.md"), "ten").unwrap();
    fs::write(root.join("2.md"), "two").unwrap();
    fs::write(root.join("1.md"), "one").unwrap();
    set_created(&root.join("1.md"), 100);
    set_created(&root.join("2.md"), 200);
    set_created(&root.join("10.md"), 200);
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    let first = text.find("# 1.md").unwrap();
    let second = text.find("# 2.md").unwrap();
    let third = text.find("# 10.md").unwrap();
    assert!(
        first < second && second < third,
        "排序应为 1.md(最早) → 2.md → 10.md（同时间按自然排序 2 在 10 前）：{text}"
    );
}

// 自然排序的数字段、空串、数字与非数字混比、前导零与全零段逐项锁定。
#[test]
fn natural_sort_scalar_cases() {
    let cases: &[(&str, &str, Ordering)] = &[
        ("", "", Ordering::Equal),
        ("", "a", Ordering::Less),
        ("a", "", Ordering::Greater),
        ("2.md", "10.md", Ordering::Less),
        ("10.md", "2.md", Ordering::Greater),
        ("a2b", "a2b", Ordering::Equal),
        ("a02", "a2", Ordering::Equal),
        ("0", "00", Ordering::Equal),
        ("999", "1000", Ordering::Less),
        ("129", "130", Ordering::Less),
        ("130", "129", Ordering::Greater),
        ("v2/ch1.md", "v10/ch1.md", Ordering::Less),
        ("1", "a", Ordering::Less),
        ("a", "1", Ordering::Greater),
        ("1", "!", Ordering::Greater),
        ("!", "1", Ordering::Less),
        ("a", "a1", Ordering::Less),
        ("a1", "a", Ordering::Greater),
        ("ab", "abc", Ordering::Less),
        ("abc", "ab", Ordering::Greater),
        ("a2b3", "a2b10", Ordering::Less),
    ];
    for (first, second, expected) in cases {
        assert_eq!(
            natural_cmp(first, second),
            *expected,
            "natural_cmp({first:?}, {second:?})"
        );
    }
}

// 覆盖 M-03：非数字段必须先按完整段比较，不能把后续数字与另一段的标点混比。
#[test]
fn natural_sort_compares_complete_nondigit_segments() {
    for (first, second) in [("a2.md", "a!.md"), ("目录2.md", "目录!.md")] {
        assert_eq!(natural_cmp(first, second), Ordering::Less);
        assert_eq!(natural_cmp(second, first), Ordering::Greater);
    }
}

// 覆盖 M-03/M-04：同创建时间时，按完整非数字段决胜的顺序须落入实际合并正文。
#[test]
fn merge_orders_by_complete_nondigit_segments() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a!.md", "a2.md"] {
        fs::write(root.join(name), name).unwrap();
        set_created(&root.join(name), 100);
    }
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    assert_eq!(
        fs::read_to_string(&output).unwrap(),
        "# a2.md\n\na2.md\n\n# a!.md\n\na!.md\n",
        "先比较非数字段 a 与 a!，不能直接把后续 2 与 ! 比较"
    );
}

// 创建时间优先于相对路径；空输入排序无事发生。
#[test]
fn sort_rows_prefers_time_then_relative_path() {
    let entry = |rel: &str| MergeEntry {
        path: PathBuf::from(rel),
        rel: rel.to_string(),
        file_name: rel.to_string(),
    };
    let t0 = SystemTime::UNIX_EPOCH;
    let t1 = t0 + Duration::from_secs(10);
    let mut rows = vec![
        (t1, entry("a.md")),
        (t0, entry("z.md")),
        (t1, entry("b10.md")),
    ];
    sort_rows(&mut rows);
    assert_eq!(
        rows.iter().map(|(_, e)| e.rel.as_str()).collect::<Vec<_>>(),
        ["z.md", "a.md", "b10.md"]
    );
    let mut empty: Vec<(SystemTime, MergeEntry)> = Vec::new();
    sort_rows(&mut empty);
    assert!(empty.is_empty());
}

// 同一文件判定的文本口径：`.`/`..` 消解、大小写与分隔符不敏感、相对路径补当前目录。
#[test]
fn same_file_path_textual_cases() {
    let cwd_file = std::env::current_dir().unwrap().join("merged.md");
    assert!(same_file_path(
        Path::new("sub/../Merged.MD"),
        Path::new("merged.md")
    ));
    assert!(same_file_path(Path::new("./a.md"), Path::new("a.md")));
    assert!(same_file_path(Path::new("merged.md"), &cwd_file));
    assert!(same_file_path(Path::new("a/b.md"), Path::new(r"a\b.md")));
    assert!(!same_file_path(Path::new("a.md"), Path::new("b.md")));
    assert!(!same_file_path(Path::new("../x.md"), Path::new("x.md")));
    assert!(!same_file_path(
        Path::new("docs/merged.md"),
        Path::new("docs/other.md")
    ));
}

// 覆盖 M-02/M-07：Unicode 小写展开相同不代表 Windows 同名；新输出不得漏排普通输入。
#[test]
fn scan_keeps_distinct_unicode_name_when_excluding_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("\u{0130}.md");
    let output = root.join("i\u{0307}.md");
    fs::write(&input, "# 原文\n").unwrap();
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    assert_eq!(entries.len(), 1, "不同 Windows 文件名不得被当作输出排除");
    assert_eq!(entries[0].path, input);
    merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(())).unwrap();
    assert_eq!(
        fs::read_to_string(&output).unwrap(),
        "# \u{0130}.md\n\n## 原文\n"
    );
    assert_eq!(fs::read_to_string(&input).unwrap(), "# 原文\n");
}

#[test]
fn output_entry_exclusion_distinguishes_case_sensitive_entries() {
    use crate::md_tools::scan::is_output_entry;
    let upper = Path::new("C:\\docs\\Report.md");
    let lower = Path::new("C:\\docs\\report.md");
    // 模拟区分大小写目录返回的规范拼写；不修改 Windows 目录属性。
    assert!(is_output_entry(upper, upper, |path| Ok(path.to_path_buf())).unwrap());
    assert!(!is_output_entry(lower, upper, |path| Ok(path.to_path_buf())).unwrap());
}

// 覆盖 H-02/U-12：已取消任务在只读扫描阶段即停止，不等到合并写入阶段。
#[test]
fn scan_honors_cancelled_control_before_reading_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("doc.md");
    fs::write(&input, "# 原文\n").unwrap();
    let control = Control::default();
    control.cancel();
    let error = scan_markdown(dir.path(), true, None, &control).expect_err("扫描阶段必须响应停止");
    assert!(format!("{error:#}").contains("取消"), "{error:#}");
    assert_eq!(fs::read_to_string(&input).unwrap(), "# 原文\n");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

// 不存在的根目录在扫描前被拒绝并说明原因。
#[test]
fn scan_missing_root_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("不存在的目录");
    let error = scan_markdown(&missing, true, None, &Control::default())
        .expect_err("不存在的根目录必须拒绝");
    assert!(
        format!("{error:#}").contains("不存在或无法访问"),
        "{error:#}"
    );
}

// 根路径穿过普通文件时按边界检查错误拒绝（非 NotFound 口径）。
#[test]
fn scan_root_under_file_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plain.md");
    fs::write(&file, "x").unwrap();
    let root = file.join("sub");
    let error = scan_markdown(&root, true, None, &Control::default())
        .expect_err("穿过普通文件的根路径必须拒绝");
    let text = format!("{error:#}");
    assert!(
        text.contains("无法检查目录边界") || text.contains("不存在或无法访问"),
        "{text}"
    );
}

// 根本身是普通文件时边界检查通过，但无子项可扫描，得到空清单。
#[test]
fn scan_file_root_yields_no_entries() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("only.md");
    fs::write(&file, "x").unwrap();
    let entries = scan_markdown(&file, true, None, &Control::default()).unwrap();
    assert!(entries.is_empty(), "{entries:?}");
}

// 相对根在当前目录下解析并扫描；测试自建的子目录用毕即删，不触碰当前目录其他内容。
#[test]
fn scan_relative_root_resolves_against_current_dir() {
    let dir = tempfile::tempdir_in(".").unwrap();
    fs::write(dir.path().join("a.md"), "# 甲\n").unwrap();
    let relative = Path::new(dir.path().file_name().unwrap());
    let entries = scan_markdown(relative, false, None, &Control::default()).unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].rel, "a.md");
    assert_eq!(entries[0].file_name, "a.md");
}
