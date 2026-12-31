use super::{manual_entry, merge_to, no_temp_files, set_created, source_bytes_under};
use crate::md_tools::{heading::HeadingShift, merge_markdown_with_events, scan_markdown};
use anyhow::anyhow;
use jchtools_file_core::control::Control;
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
};

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "设备拒绝写入"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn shift_all(input: &[u8]) -> Vec<u8> {
    let mut shifter = HeadingShift::default();
    let mut out = Vec::new();
    let mut start = 0;
    while start < input.len() {
        let end = input[start..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(input.len(), |p| start + p + 1);
        shifter.feed(&input[start..end], &mut out).unwrap();
        start = end;
    }
    shifter.finish(&mut out).unwrap();
    out
}

// 覆盖 M-04/M-05（文件名一级标题 + ATX 标题整体下移一级；六级封顶）
#[test]
fn merge_shifts_atx_headings_and_adds_file_header() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("abc.md"),
        "# 第一章\n\n正文\n\n## 说明\n\n### 三级\n\n#### 四级\n\n##### 五级\n\n###### 六级\n",
    )
    .unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    let expected = "# abc.md\n\n## 第一章\n\n正文\n\n### 说明\n\n#### 三级\n\n##### 四级\n\n###### 五级\n\n###### 六级\n";
    assert_eq!(text, expected, "标题下移一级且六级封顶（不产生七级）");
    assert!(!text.contains("#######"), "不得出现七级标题");
}

// 覆盖 M-05（Setext 标题：= → ATX 二级、- → ATX 三级）
#[test]
fn merge_converts_setext_headings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("s.md"),
        "标题甲\n======\n\n正文段\n\n标题乙\n------\n\n尾段\n",
    )
    .unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    let expected = "# s.md\n\n## 标题甲\n\n正文段\n\n### 标题乙\n\n尾段\n";
    assert_eq!(text, expected, "Setext 下划线转 ATX 且下划线行不再输出");
}

#[test]
fn merge_setext_accepts_trailing_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let merged = super::merge_single(dir.path(), "a.md", "甲\n===\t\r\n乙\n--- \t\n");
    assert_eq!(merged, "# a.md\n\n## 甲\r\n### 乙\n");
}

#[test]
fn merge_prefers_thematic_breaks_to_list_prefixes_before_fences() {
    for (rule, fence) in [("- - -", "~~~"), ("   *\t* *  ", "```")] {
        let dir = tempfile::tempdir().unwrap();
        let code = format!("{rule}\n  {fence}bash\n# shell comment\n{fence}\n");
        let merged = super::merge_single(dir.path(), "a.md", &format!("{code}# 正文\n"));
        assert_eq!(merged, format!("# a.md\n\n{code}## 正文\n"));
    }
}

#[test]
fn merge_ends_nested_list_fence_when_returning_to_parent_item() {
    let dir = tempfile::tempdir().unwrap();
    let code = "- - - ~~~bash\n      # shell comment\n";
    let merged = super::merge_single(dir.path(), "a.md", &format!("{code}  # 正文\n"));
    assert_eq!(merged, format!("# a.md\n\n{code}  ## 正文\n"));
}

#[test]
fn merge_closes_tab_separated_list_fence_before_parent_heading() {
    let dir = tempfile::tempdir().unwrap();
    let body = "- -\t```\n    # code\n    ```\n  # after\n";
    let merged = super::merge_single(dir.path(), "a.md", body);
    assert_eq!(
        merged,
        "# a.md\n\n- -\t```\n    # code\n    ```\n  ## after\n"
    );
}

#[test]
fn merge_list_fences_use_tab_stops_including_parent_columns() {
    let dir = tempfile::tempdir().unwrap();
    let body =
        "> -\t```rs\n>   # code\n>   ```\n# after\n\n- 1.\t~~~\n\t\t# code\n\t\t~~~\n# end\n";
    let merged = super::merge_single(dir.path(), "a.md", body);
    assert_eq!(
        merged,
        "# a.md\n\n> -\t```rs\n>   # code\n>   ```\n## after\n\n- 1.\t~~~\n\t\t# code\n\t\t~~~\n## end\n"
    );
}

// 覆盖 M-05（小数点后的数字不是有序列表标记，后接 Setext 下划线仍须转换）
#[test]
fn merge_converts_setext_after_decimal_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("decimal.md"), "3.14\n---\n\n1. 列表项\n---\n").unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    assert_eq!(
        text, "# decimal.md\n\n### 3.14\n\n1. 列表项\n---\n",
        "普通数字文本后面的 Setext 下划线应转换，有序列表不应误转：{text:?}"
    );
}

// 覆盖 M-04/M-05（带 UTF-8 BOM 的文件：首行 ATX 标题仍须下移一级，BOM 剥除不残留）
#[test]
fn merge_shifts_first_atx_heading_in_bom_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut content = String::from("\u{FEFF}");
    content.push_str("# 标题\n\n正文\n");
    fs::write(root.join("bom.md"), &content).unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    assert_eq!(
        text, "# bom.md\n\n## 标题\n\n正文\n",
        "带 BOM 文件的首行 ATX 标题必须下移一级：{text:?}"
    );
    assert!(
        !text.contains('\u{FEFF}'),
        "文件开头 BOM 必须剥除，不得残留在输出中：{text:?}"
    );
}

// 覆盖 M-04/M-05（带 UTF-8 BOM 的文件：首行 Setext 标题转换为二级 ATX 且不含 BOM 字节）
#[test]
fn merge_converts_first_setext_heading_in_bom_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut content = String::from("\u{FEFF}");
    content.push_str("标题\n====\n\n正文\n");
    fs::write(root.join("bom.md"), &content).unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    assert_eq!(
        text, "# bom.md\n\n## 标题\n\n正文\n",
        "带 BOM 文件的首行 Setext 标题必须转换为二级 ATX：{text:?}"
    );
    assert!(
        !text.contains('\u{FEFF}'),
        "文件开头 BOM 必须剥除，不得嵌进转换后的标题文本：{text:?}"
    );
}

// 覆盖 M-04/M-05（BOM 只在文件开头剥除一次：无 BOM 文件行为不变，
// 文件中间出现的 U+FEFF 字节按普通文本原样保留）
#[test]
fn merge_strips_bom_only_at_file_start() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("plain.md"), "# 普通\n\n正文\n").unwrap();
    fs::write(root.join("mid.md"), "开头\n\n零宽\u{FEFF}夹在中间\n").unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    assert!(
        text.contains("# plain.md\n\n## 普通\n\n正文\n"),
        "无 BOM 文件行为不变：{text:?}"
    );
    assert!(
        text.contains("零宽\u{FEFF}夹在中间"),
        "文件中间的 U+FEFF 不是 BOM，必须原样保留：{text:?}"
    );
}

// 覆盖 M-05（Setext 不误伤：空行后的 --- 是分隔线不是标题；列表项后的 --- 不是标题）
#[test]
fn merge_keeps_thematic_break_and_list_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("t.md"), "段落一\n\n---\n\n- 列表项\n\n---\n").unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    assert!(text.contains("\n---\n"), "thematic break 保持原样：{text}");
    assert!(text.contains("- 列表项"), "列表项保持原样：{text}");
    assert!(
        !text.contains("## 段落一"),
        "空行后的 --- 不得把上一段变成标题：{text}"
    );
    assert!(
        !text.contains("### - 列表项"),
        "列表项后的 --- 不是 Setext：{text}"
    );
}

// 覆盖 M-04/M-05：独立分隔线不是 Setext 标题文本，其后的下划线不得改写它。
#[test]
fn merge_keeps_thematic_break_before_setext_underline() {
    for marker in ["---", "***", "___", "- - -", "* * *", "_ _ _"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = format!("{marker}\n===\n\n普通文本\n---\n");
        fs::write(root.join("break.md"), &source).unwrap();
        let output = root.join("merged.md");
        merge_to(root, true, &output);
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            format!("# break.md\n\n{marker}\n===\n\n### 普通文本\n"),
            "分隔线不得当作标题文本；普通文本仍须转换"
        );
        assert_eq!(fs::read_to_string(root.join("break.md")).unwrap(), source);
    }
}

// 覆盖 M-06（fenced code block 内形似标题的内容原样保留；``` 与 ~~~ 都支持）
#[test]
fn merge_protects_fenced_code_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("c.md"),
        "# 真标题\n\n```bash\n# shell comment\necho hello\n```\n\n~~~\n## not a heading\n### deep\n~~~\n\n## after\n",
    )
    .unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    assert!(text.contains("## 真标题"), "代码块外标题正常下移：{text}");
    assert!(
        text.contains("# shell comment") && !text.contains("## shell comment"),
        "``` 内的 # 行必须原样：{text}"
    );
    assert!(
        text.contains("## not a heading") && !text.contains("### not a heading"),
        "~~~ 内的 ## 行必须原样：{text}"
    );
    assert!(
        text.contains("### deep") && !text.contains("#### deep"),
        "~~~ 内的 ### 行必须原样：{text}"
    );
    assert!(
        text.contains("### after"),
        "代码块结束后标题恢复下移：{text}"
    );
}

// 覆盖 M-04/M-06（带语言标注的 fence 与缩进 fence）
#[test]
fn merge_handles_info_string_and_indented_fence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("i.md"),
        "```rust\n# [dependencies]\n```\n\n   ```text\n   # indented fence\n   ```\n\n# 尾标题\n",
    )
    .unwrap();
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    let text = fs::read_to_string(&output).unwrap();
    assert!(
        text.contains("# [dependencies]") && !text.contains("## [dependencies]"),
        "info string fence 内原样：{text}"
    );
    assert!(
        text.contains("# indented fence") && !text.contains("## indented fence"),
        "缩进 fence 内原样：{text}"
    );
    assert!(text.contains("## 尾标题"), "fence 后标题下移：{text}");
}

// 覆盖 M-05/M-06：闭合 fence 后的空格和制表符不延长代码块保护范围。
#[test]
fn merge_closes_fence_with_trailing_tabs() {
    for fence in ["```", "~~~"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = format!("{fence}text\n# 原样\n{fence} \t\n# 下移\n");
        fs::write(root.join("fence.md"), &source).unwrap();
        let output = root.join("merged.md");
        merge_to(root, true, &output);
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            format!("# fence.md\n\n{fence}text\n# 原样\n{fence} \t\n## 下移\n")
        );
        assert_eq!(fs::read_to_string(root.join("fence.md")).unwrap(), source);
    }
}

#[test]
fn merge_protects_container_fences_and_tab_indented_code_without_hiding_headings() {
    let original = b"- ```text\n  # code\n  ```\n\n1. item\n\n   ~~~~lang\n   # ordered code\n\n# after list\n\n> ~~~\n> # quoted code\n\n# after quote\n\n\tindented code\n---\n\n```literal```\n# actual heading\n";
    let expected = b"- ```text\n  # code\n  ```\n\n1. item\n\n   ~~~~lang\n   # ordered code\n\n## after list\n\n> ~~~\n> # quoted code\n\n## after quote\n\n\tindented code\n---\n\n```literal```\n## actual heading\n";
    assert_eq!(shift_all(original), expected.as_slice());
}

#[test]
fn merge_ends_an_open_fence_before_the_next_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let code = b"````text\r\n# not a heading";
    fs::write(root.join("a.md"), code).unwrap();
    fs::write(root.join("b.md"), "# Heading\n").unwrap();
    set_created(&root.join("a.md"), 100);
    set_created(&root.join("b.md"), 200);
    let output = root.join("merged.md");
    merge_to(root, false, &output);
    assert_eq!(
        fs::read_to_string(output).unwrap(),
        "# a.md\n\n````text\r\n# not a heading\n````\n\n# b.md\n\n## Heading\n"
    );
    assert_eq!(fs::read(root.join("a.md")).unwrap(), code);
}

#[test]
fn merge_keeps_filename_and_setext_trailing_hashes_as_literal_title_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let name = "[草稿](备忘).md";
    fs::write(root.join(name), "章节 ###\n===\n\n普通#\n---\n").unwrap();
    let output = root.join("merged.md");
    merge_to(root, false, &output);
    assert_eq!(
        fs::read_to_string(output).unwrap(),
        "# \\[草稿\\](备忘).md\n\n## 章节 ##\\#\n\n### 普通#\n"
    );
}

#[test]
fn merge_rejects_utf16_and_non_utf8_without_replacing_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("bad.md");
    let output = root.join("merged.md");
    for contents in [&b"\xff\xfe#\0 \0a\0\n\0"[..], &b"# fine\nbad: \xff"[..]] {
        fs::write(&input, contents).unwrap();
        fs::write(&output, "旧结果").unwrap();
        let entries = scan_markdown(root, false, Some(&output), &Control::default()).unwrap();
        let error = merge_markdown_with_events(&entries, &output, true, &Control::default(), &|_| Ok(()))
            .expect_err("非 UTF-8 文本不能生成混合编码结果");
        let message = format!("{error:#}");
        assert!(message.contains("UTF-8") && message.contains("bad.md"), "{message}");
        assert_eq!(fs::read(&input).unwrap(), contents);
        assert_eq!(fs::read_to_string(&output).unwrap(), "旧结果");
        assert!(no_temp_files(root).is_empty());
    }
}

// 覆盖 M-02/M-04/M-08/M-10（原文件不修改；无换行结尾的文件之间不粘连）
#[test]
fn merge_keeps_sources_untouched_and_separates_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.md"), "# 甲\n\n内容甲没有结尾换行").unwrap();
    fs::write(root.join("b.md"), "# 乙\n\n内容乙\n").unwrap();
    set_created(&root.join("a.md"), 100);
    set_created(&root.join("b.md"), 200);
    let output = root.join("merged.md");
    let before = source_bytes_under(root);
    merge_to(root, true, &output);
    let after: Vec<(String, Vec<u8>)> = source_bytes_under(root)
        .into_iter()
        .filter(|(name, _)| !name.ends_with("merged.md"))
        .collect();
    assert_eq!(before, after, "合并不得修改任何原文件（M-02）");
    let text = fs::read_to_string(&output).unwrap();
    assert!(
        text.contains("内容甲没有结尾换行\n\n# b.md"),
        "上一文件末行与下一文件标题之间必须有空行：{text:?}"
    );
}

// 覆盖 M-07（输出文件位于被扫描目录中时不作为输入；已存在且未确认覆盖时拒绝写入）
#[test]
fn merge_excludes_own_output_and_refuses_silent_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.md"), "# 甲").unwrap();
    fs::write(root.join("old-merged.md"), "上次合并的输出").unwrap();
    let entries = scan_markdown(
        root,
        true,
        Some(&root.join("old-merged.md")),
        &Control::default(),
    )
    .unwrap();
    let error = merge_markdown_with_events(
        &entries,
        &root.join("old-merged.md"),
        false,
        &Control::default(),
        &|_| Ok(()),
    )
    .expect_err("已存在且未确认覆盖必须报错");
    assert!(error.to_string().contains("未确认覆盖"), "{error:#}");
    assert_eq!(
        fs::read_to_string(root.join("old-merged.md")).unwrap(),
        "上次合并的输出",
        "拒绝写入时不得破坏已有文件"
    );
    let output = root.join("merged.md");
    let stats = merge_to(root, true, &output);
    assert_eq!(
        stats.files, 2,
        "旧输出（非本次输出）作为普通输入参与：{stats:?}"
    );
    let text = fs::read_to_string(&output).unwrap();
    assert!(text.contains("# old-merged.md"), "{text}");
    let again = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    assert_eq!(again.len(), 2, "本次输出文件不得作为输入参与合并（M-07）");
}

// 覆盖 M-07（输出排除不依赖路径大小写拼写）
#[test]
fn merge_excludes_output_regardless_of_path_casing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.md"), "# 甲").unwrap();
    fs::write(root.join("merged.md"), "旧输出").unwrap();
    let lowered = PathBuf::from(root.display().to_string().to_lowercase());
    let output = lowered.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    let rels: Vec<String> = entries.iter().map(|e| e.rel.clone()).collect();
    assert_eq!(
        rels,
        vec!["a.md".to_string()],
        "大小写拼写不同的同一输出文件必须被排除（M-07）：{rels:?}"
    );
}

// 覆盖 M-07（大文件流式处理正确性：5MB 输入的合并输出包含全部内容）
#[test]
fn merge_handles_large_file_streaming() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let paragraph = "这一段是用于构造大文件的中文内容，长度固定，重复填充。\n";
    let mut big = String::with_capacity(5 * 1024 * 1024 + 256);
    big.push_str("# 大文件\n\n");
    while big.len() < 5 * 1024 * 1024 {
        big.push_str(paragraph);
    }
    fs::write(root.join("big.md"), &big).unwrap();
    let output = root.join("merged.md");
    let stats = merge_to(root, true, &output);
    assert_eq!(stats.files, 1);
    let text = fs::read_to_string(&output).unwrap();
    let expected = format!("# big.md\n\n#{big}");
    assert_eq!(text, expected, "大文件标题下移且全部正文完整保留");
}

// 空文件与仅 BOM 文件只贡献文件标题，后续文件不因空内容多插分隔空行。
#[test]
fn merge_empty_and_bom_only_files_headers_only_and_no_extra_separator() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("empty.md"), "").unwrap();
    fs::write(root.join("bom.md"), [0xEF, 0xBB, 0xBF]).unwrap();
    fs::write(root.join("second.md"), "# 乙\n").unwrap();
    set_created(&root.join("empty.md"), 100);
    set_created(&root.join("bom.md"), 200);
    set_created(&root.join("second.md"), 300);
    let output = root.join("merged.md");
    merge_to(root, true, &output);
    assert_eq!(
        fs::read_to_string(&output).unwrap(),
        "# empty.md\n\n# bom.md\n\n# second.md\n\n## 乙\n"
    );
}

// ATX/Setext/块起始判定的边界形态逐项锁定（直接驱动标题状态机，字节精确）。
#[test]
fn heading_edge_forms_shift_exactly() {
    let cases: &[(&str, &str)] = &[
        ("   # 三格缩进标题\n", "   ## 三格缩进标题\n"),
        ("    # 四格不是标题\n", "    # 四格不是标题\n"),
        ("#无空格不是标题\n\n", "#无空格不是标题\n\n"),
        ("####### 七级不是标题\n\n", "####### 七级不是标题\n\n"),
        ("#\n", "##\n"),
        ("#\t制表标题\n", "##\t制表标题\n"),
        ("# 标题\r\n正文\r\n", "## 标题\r\n正文\r\n"),
        ("标题\r\n===\r\n", "## 标题\r\n"),
        ("  标题\n  ===   \n", "  ## 标题\n"),
        ("标题\n    ===\n正文\n", "标题\n    ===\n正文\n"),
        ("42\n===\n", "## 42\n"),
        ("1234567890. 长数字\n---\n", "### 1234567890. 长数字\n"),
        ("1.\n---\n", "1.\n---\n"),
        ("-\n===\n", "-\n===\n"),
        ("正文无换行", "正文无换行"),
        ("# 无换行标题", "## 无换行标题\n"),
        ("   \n\t\n正文\n", "   \n\t\n正文\n"),
    ];
    for (input, expected) in cases {
        assert_eq!(
            shift_all(input.as_bytes()).as_slice(),
            expected.as_bytes(),
            "输入：{input:?}"
        );
    }
}

// fence 闭合/未闭合/缩进过深等边界逐项锁定。
#[test]
fn fence_edge_forms_shift_exactly() {
    let cases: &[(&str, &str)] = &[
        (
            "````\n```\n# 代码内\n````\n# 代码外\n",
            "````\n```\n# 代码内\n````\n## 代码外\n",
        ),
        (
            "```\ncode\n    ```\n# 仍在代码内\n```\n# 外\n",
            "```\ncode\n    ```\n# 仍在代码内\n```\n## 外\n",
        ),
        (
            "```\n```x\n# 代码内\n```\n# 外\n",
            "```\n```x\n# 代码内\n```\n## 外\n",
        ),
        ("~~~\n~~~\t \n# 外\n", "~~~\n~~~\t \n## 外\n"),
        ("```\n# 代码内\n", "```\n# 代码内\n"),
        ("    ```\n# 标题\n", "    ```\n## 标题\n"),
        (
            "```\n\n# 代码内\n```\n# 外\n",
            "```\n\n# 代码内\n```\n## 外\n",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(
            shift_all(input.as_bytes()).as_slice(),
            expected.as_bytes(),
            "输入：{input:?}"
        );
    }
}

// 标题状态机的已写/换行结尾标记供合并层文件分隔判定。
#[test]
fn heading_state_flags_track_writes_and_endings() {
    let mut shifter = HeadingShift::default();
    let mut out = Vec::new();
    shifter.feed("# 标题".as_bytes(), &mut out).unwrap();
    assert!(shifter.wrote_any);
    assert!(
        shifter.ended_newline,
        "ATX 无换行时强制补换行，视为换行结尾"
    );
    let mut shifter = HeadingShift::default();
    shifter.feed("正文无换行".as_bytes(), &mut out).unwrap();
    assert!(!shifter.wrote_any, "暂缓行尚未写出");
    shifter.finish(&mut out).unwrap();
    assert!(shifter.wrote_any);
    assert!(!shifter.ended_newline);
    let mut shifter = HeadingShift::default();
    shifter.finish(&mut out).unwrap();
    assert!(!shifter.wrote_any);
}

// 每一类写入失败都必须向上传播明确上下文，而不是静默成功。
#[test]
fn heading_write_failures_propagate_with_context() {
    let mut shifter = HeadingShift::default();
    let error = shifter.feed(b"```\n", &mut FailingWriter).unwrap_err();
    assert!(format!("{error:#}").contains("fence 行"), "{error:#}");

    let mut shifter = HeadingShift::default();
    let mut sink = Vec::new();
    shifter.feed(b"```\n", &mut sink).unwrap();
    let error = shifter
        .feed("# 代码行\n".as_bytes(), &mut FailingWriter)
        .unwrap_err();
    assert!(format!("{error:#}").contains("代码块行"), "{error:#}");

    let mut shifter = HeadingShift::default();
    let error = shifter
        .feed("# 标题\n".as_bytes(), &mut FailingWriter)
        .unwrap_err();
    assert!(format!("{error:#}").contains("标题行"), "{error:#}");

    let mut shifter = HeadingShift::default();
    let error = shifter
        .feed("- 列表项\n".as_bytes(), &mut FailingWriter)
        .unwrap_err();
    assert!(format!("{error:#}").contains("普通行"), "{error:#}");

    let mut shifter = HeadingShift::default();
    let mut sink = Vec::new();
    shifter.feed("文本行\n".as_bytes(), &mut sink).unwrap();
    let error = shifter
        .feed("下一行\n".as_bytes(), &mut FailingWriter)
        .unwrap_err();
    assert!(format!("{error:#}").contains("文本行"), "{error:#}");

    let mut shifter = HeadingShift::default();
    shifter.feed("标题\n".as_bytes(), &mut sink).unwrap();
    let error = shifter.feed(b"===\n", &mut FailingWriter).unwrap_err();
    assert!(format!("{error:#}").contains("Setext 转换"), "{error:#}");

    let mut shifter = HeadingShift::default();
    shifter.feed("文本行\n".as_bytes(), &mut sink).unwrap();
    let error = shifter.finish(&mut FailingWriter).unwrap_err();
    assert!(format!("{error:#}").contains("收尾行"), "{error:#}");
}

// 进度回调失败必须中止合并且不落盘、不留临时文件（同时覆盖逐项结果的非 IO 失败日志分支）。
#[test]
fn merge_callback_error_at_started_aborts_without_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.md"), "# 甲\n").unwrap();
    let output = root.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    let error = merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| {
        Err(anyhow!("进度回调失败"))
    })
    .expect_err("回调失败必须中止合并");
    assert!(format!("{error:#}").contains("进度回调失败"), "{error:#}");
    assert!(!output.exists());
    assert!(no_temp_files(root).is_empty(), "{:?}", no_temp_files(root));
    assert_eq!(fs::read_to_string(root.join("a.md")).unwrap(), "# 甲\n");
}

// 输入文件已消失时明确报错且不产生输出（同时覆盖逐项结果的 IO 失败日志分支）。
#[test]
fn merge_missing_input_fails_without_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let output = root.join("merged.md");
    let entries = vec![manual_entry(root.join("gone.md"))];
    let error =
        merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(()))
            .expect_err("输入不存在必须报错");
    assert!(
        format!("{error:#}").contains("打开输入文件失败"),
        "{error:#}"
    );
    assert!(!output.exists());
    assert!(no_temp_files(root).is_empty(), "{:?}", no_temp_files(root));
}

// 以目录冒充输入文件时合并失败、不落盘，且不破坏该目录。
#[test]
fn merge_directory_input_fails_without_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fake = root.join("dir.md");
    fs::create_dir(&fake).unwrap();
    let output = root.join("merged.md");
    let entries = vec![manual_entry(fake.clone())];
    let error =
        merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(()))
            .expect_err("目录作为输入必须报错");
    let text = format!("{error:#}");
    assert!(
        text.contains("打开输入文件失败") || text.contains("读取输入文件失败"),
        "{text}"
    );
    assert!(!output.exists());
    assert!(fake.is_dir());
    assert!(no_temp_files(root).is_empty(), "{:?}", no_temp_files(root));
}

#[test]
fn merge_preserves_output_created_after_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("a.md");
    fs::write(&input, "# 甲\n").unwrap();
    let output = dir.path().join("merged.md");
    let result = merge_markdown_with_events(
        &[manual_entry(input)],
        &output,
        false,
        &Control::default(),
        &|event| {
            if matches!(event, crate::md_tools::MdProgress::FileCompleted(..)) {
                fs::write(&output, "其他任务")?;
            }
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(output).unwrap(), "其他任务");
    assert!(no_temp_files(dir.path()).is_empty());
}

// 输出父路径被普通文件占用时明确报错，原文件不动。
#[test]
fn merge_output_parent_is_file_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.md"), "# 甲\n").unwrap();
    fs::write(root.join("blocker"), "占用").unwrap();
    let entries = scan_markdown(root, true, None, &Control::default()).unwrap();
    let output = root.join("blocker").join("merged.md");
    let error =
        merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(()))
            .expect_err("输出父路径是文件必须报错");
    assert!(
        format!("{error:#}").contains("创建输出目录失败"),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(root.join("blocker")).unwrap(), "占用");
    assert!(no_temp_files(root).is_empty(), "{:?}", no_temp_files(root));
}

// 无目录部分的裸文件名输出：父目录回退当前目录，成功后在当前目录落盘。
#[test]
fn merge_bare_filename_output_uses_current_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.md"), "# 甲\n").unwrap();
    let entries = vec![manual_entry(root.join("a.md"))];
    let mut name = root.file_name().unwrap().to_os_string();
    name.push(".md");
    let output = PathBuf::from(name);
    let stats =
        merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(()))
            .unwrap();
    let content = fs::read_to_string(&output);
    fs::remove_file(&output).unwrap();
    assert_eq!(stats.files, 1);
    assert_eq!(content.unwrap(), "# a.md\n\n## 甲\n");
}

// 无输入条目时生成空输出且不发出逐项事件。
#[test]
fn merge_no_entries_creates_empty_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let output = root.join("merged.md");
    let events = std::cell::Cell::new(0usize);
    let stats = merge_markdown_with_events(&[], &output, false, &Control::default(), &|_| {
        events.set(events.get() + 1);
        Ok(())
    })
    .unwrap();
    assert_eq!(stats.files, 0);
    assert_eq!(events.get(), 0);
    assert_eq!(fs::read(&output).unwrap(), b"");
    assert!(no_temp_files(root).is_empty(), "{:?}", no_temp_files(root));
}

// 输出与输入硬链接同实体时，合并入口在覆盖确认之前拒绝（即使 overwrite=true）。
#[test]
fn merge_direct_reject_hardlink_alias_before_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let original = "# 原始内容\n".as_bytes();
    fs::write(root.join("a.md"), original).unwrap();
    let output = root.join("out.md");
    fs::hard_link(root.join("a.md"), &output).unwrap();
    let entries = vec![manual_entry(root.join("a.md"))];
    let error =
        merge_markdown_with_events(&entries, &output, true, &Control::default(), &|_| Ok(()))
            .expect_err("同实体输出必须拒绝");
    assert!(format!("{error:#}").contains("同一个文件"), "{error:#}");
    assert_eq!(fs::read(root.join("a.md")).unwrap(), original);
    assert_eq!(fs::read(&output).unwrap(), original);
}

// 别名检查遇到取不到身份标识的输入时跳过该项，继续由打开输入给出明确错误。
#[test]
fn merge_alias_check_skips_missing_entry_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let output = root.join("merged.md");
    fs::write(&output, "旧输出").unwrap();
    let entries = vec![manual_entry(root.join("gone.md"))];
    let error =
        merge_markdown_with_events(&entries, &output, true, &Control::default(), &|_| Ok(()))
            .expect_err("输入不存在必须报错");
    assert!(
        format!("{error:#}").contains("打开输入文件失败"),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(&output).unwrap(), "旧输出");
    assert!(no_temp_files(root).is_empty(), "{:?}", no_temp_files(root));
}
