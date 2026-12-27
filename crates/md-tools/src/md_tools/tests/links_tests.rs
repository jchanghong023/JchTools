use super::no_temp_files;
#[cfg(windows)]
use super::{make_junction, mark_other_reparse, unresolvable_output, verify_split_output};
use crate::md_tools::{
    conflicting_outputs, merge_markdown_with_events, output_entry_exists, plan_splits,
    run_split_with_events, scan_markdown, split_names,
};
use jchtools_file_core::control::Control;
use std::{fs, io::Write as _};

// 根目录内的 junction 子目录整树跳过：其目标树不在本根下时绝不读取。
#[cfg(windows)]
#[test]
fn scan_skips_junction_subdirectory_tree() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.md"), "不应读取\n").unwrap();
    let root = dir.path().join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("plain.md"), "普通正文\n").unwrap();
    let link = root.join("linked");
    make_junction(&link, &outside);

    let deep = scan_markdown(&root, true, None, &Control::default()).unwrap();
    let flat = scan_markdown(&root, false, None, &Control::default()).unwrap();
    let deep_rels: Vec<&str> = deep.iter().map(|e| e.rel.as_str()).collect();
    fs::remove_dir(&link).unwrap();
    assert_eq!(deep_rels, ["plain.md"], "junction 子树不得纳入扫描");
    assert_eq!(flat.len(), 1);
    assert_eq!(
        fs::read_to_string(outside.join("secret.md")).unwrap(),
        "不应读取\n"
    );
}

// 覆盖 M-02/S-04：FILE_ATTRIBUTE_REPARSE_POINT 不限于 symlink/junction，
// 文件与目录均须跳过；不能读取受保护目录的后代或把受保护 .md 纳入合并。
#[cfg(windows)]
#[test]
fn scan_skips_non_symlink_reparse_entries() {
    use std::os::windows::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("plain.md"), "普通正文\n").unwrap();
    fs::write(root.join("protected.md"), "受保护正文\n").unwrap();
    fs::create_dir(root.join("protected-tree")).unwrap();
    for path in [root.join("protected.md"), root.join("protected-tree")] {
        mark_other_reparse(&path);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_ne!(meta.file_attributes() & 0x400, 0);
        assert!(!meta.file_type().is_symlink(), "必须覆盖非符号链接属性分支");
    }
    let output = root.join("merged.md");
    for recursive in [false, true] {
        let entries = scan_markdown(root, recursive, Some(&output), &Control::default()).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.rel.as_str())
                .collect::<Vec<_>>(),
            ["plain.md"],
            "普通文件正常纳入，其他 reparse 文件与目录整树排除"
        );
    }
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(())).unwrap();
    assert_eq!(
        fs::read_to_string(output).unwrap(),
        "# plain.md\n\n普通正文\n"
    );
}

// F21，M-11：冲突预览必须包含普通文件与不可解析 reparse 目录项。
#[cfg(windows)]
#[test]
fn conflict_preview_includes_unresolvable_output_entry() {
    let dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path().join("parts");
    fs::create_dir(&out_dir).unwrap();
    let names = split_names("document.md", 3);
    let ordinary = out_dir.join(&names[0]);
    let unresolvable = out_dir.join(&names[1]);
    fs::write(&ordinary, "已有分片\n").unwrap();
    let before = unresolvable_output::create(&unresolvable);
    assert!(output_entry_exists(&ordinary));
    assert!(output_entry_exists(&unresolvable));
    assert!(output_entry_exists(&out_dir));
    assert!(!output_entry_exists(&out_dir.join(&names[2])));

    assert_eq!(
        conflicting_outputs(&out_dir, &names, &Control::default()).unwrap(),
        vec![ordinary.clone(), unresolvable.clone()],
        "M-11：确认框预览不得遗漏已存在但无法跟随的 reparse 输出目录项"
    );
    assert_eq!(fs::read(&ordinary).unwrap(), "已有分片\n".as_bytes());
    assert_eq!(unresolvable_output::snapshot(&unresolvable), before);
    assert!(!out_dir.join(&names[2]).exists());
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 2);
}

// F21，M-07：未授权时必须保留原始不可解析目录项，授权后替换为正确普通合并输出。
#[cfg(windows)]
#[test]
fn merge_preserves_unresolvable_output_without_overwrite_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let input_dir = dir.path().join("input");
    let input = input_dir.join("source.md");
    let source = "# 原始内容\n";
    fs::create_dir_all(&input_dir).unwrap();
    fs::write(&input, source).unwrap();
    let output = dir.path().join("merged.md");
    let before = unresolvable_output::create(&output);
    let control = Control::default();
    let entries = scan_markdown(&input_dir, true, Some(&output), &control).unwrap();
    let events = std::cell::RefCell::new(Vec::new());

    let result = merge_markdown_with_events(&entries, &output, false, &control, &|event| {
        events.borrow_mut().push(event);
        Ok(())
    });
    assert_eq!(
        unresolvable_output::snapshot(&output),
        before,
        "M-07：没有覆盖授权时，合并不得更改或替换原始输出目录项；结果：{result:?}"
    );
    let error = result.expect_err("M-07：已有输出目录项必须先请求覆盖授权");
    assert!(error.to_string().contains("未确认覆盖"), "{error:#}");
    assert!(events.borrow().is_empty(), "冲突预检失败时不得开始处理输入");
    assert_eq!(fs::read(&input).unwrap(), source.as_bytes());
    assert_eq!(fs::read_dir(&input_dir).unwrap().count(), 1);
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        2,
        "未授权任务不得留下任何新输出"
    );

    merge_markdown_with_events(&entries, &output, true, &control, &|_| Ok(())).unwrap();
    unresolvable_output::assert_regular_output(&output, "# source.md\n\n## 原始内容\n".as_bytes());
    assert_eq!(fs::read(&input).unwrap(), source.as_bytes());
    assert_eq!(fs::read_dir(&input_dir).unwrap().count(), 1);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

// F21，M-08/M-11：第二分片的不可解析目录项是整次冲突，未经确认不能先写第一片。
#[cfg(windows)]
#[test]
fn split_preserves_unresolvable_output_without_overwrite_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("document.md");
    let source = "0123456789";
    fs::write(&input, source).unwrap();
    let out_dir = dir.path().join("parts");
    fs::create_dir(&out_dir).unwrap();
    let first = out_dir.join("document_001.md");
    let unresolvable = out_dir.join("document_002.md");
    let before = unresolvable_output::create(&unresolvable);
    let control = Control::default();
    let plan = plan_splits(&input, 5, &control).unwrap();
    let events = std::cell::RefCell::new(Vec::new());

    let result = run_split_with_events(&input, &plan, &out_dir, false, &control, &|event| {
        events.borrow_mut().push(event);
        Ok(())
    });
    assert_eq!(
        unresolvable_output::snapshot(&unresolvable),
        before,
        "M-11：没有覆盖授权时，拆分不得更改或替换原始输出目录项；结果：{result:?}"
    );
    let error = result.expect_err("M-11：已有输出目录项必须先请求覆盖授权");
    assert!(error.to_string().contains("未确认覆盖"), "{error:#}");
    assert!(
        !first.exists(),
        "M-11：发现后续分片冲突时，第一片也不能写入"
    );
    assert!(events.borrow().is_empty(), "冲突预检失败时不得开始写分片");
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 1);
    assert_eq!(fs::read(&input).unwrap(), source.as_bytes());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);

    assert_eq!(
        run_split_with_events(&input, &plan, &out_dir, true, &control, &|_| Ok(())).unwrap(),
        10
    );
    unresolvable_output::assert_regular_output(&first, b"01234");
    unresolvable_output::assert_regular_output(&unresolvable, b"56789");
    verify_split_output(&input, &out_dir, 2, 5);
    assert_eq!(fs::read(&input).unwrap(), source.as_bytes());
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 2);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

// 输出身份别名检查的三个出口：输出不存在直接放行、输入不存在跳过该项、
// 已取消时在第一检查点停下。
#[test]
fn reject_aliasing_output_direct_cases() {
    use crate::md_tools::scan::reject_output_aliasing_input;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let entries_missing = vec![super::manual_entry(root.join("gone.md"))];
    // 输出不存在：快照失败即放行（不阻断后续由打开输入报错）。
    reject_output_aliasing_input(
        &root.join("absent.md"),
        &entries_missing,
        &Control::default(),
    )
    .unwrap();
    // 输出存在而输入不存在：该项跳过后放行。
    fs::write(root.join("out.md"), "旧输出").unwrap();
    reject_output_aliasing_input(&root.join("out.md"), &entries_missing, &Control::default())
        .unwrap();
    // 已取消：首个检查点即报错。
    let control = Control::default();
    control.cancel();
    let error = reject_output_aliasing_input(&root.join("out.md"), &entries_missing, &control)
        .expect_err("别名检查必须响应取消");
    assert!(format!("{error:#}").contains("取消"), "{error:#}");
}

// 任务临时文件在输出目录内独占创建，名称不以 .md 结尾且互不重名；目录不存在时明确报错。
#[test]
fn create_temp_output_names_and_failure() {
    use crate::md_tools::output::create_md_temp_output;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (first_path, mut first_file) = create_md_temp_output(root).unwrap();
    let (second_path, _second_file) = create_md_temp_output(root).unwrap();
    assert_ne!(first_path, second_path);
    for path in [&first_path, &second_path] {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".jchtools-md-out-"), "{name}");
        assert!(name.ends_with(".tmp"), "{name}");
        assert!(output_entry_exists(path));
    }
    first_file.write_all("临时内容".as_bytes()).unwrap();
    drop(first_file);
    assert_eq!(fs::read(&first_path).unwrap(), "临时内容".as_bytes());

    let error = create_md_temp_output(&root.join("不存在的目录"))
        .map(|_| ())
        .expect_err("目录不存在时创建临时文件必须报错");
    assert!(
        format!("{error:#}").contains("创建输出临时文件失败"),
        "{error:#}"
    );
    assert_eq!(
        no_temp_files(root).len(),
        2,
        "两次成功创建的临时文件仍在（未提交前不自动删除）"
    );
}
