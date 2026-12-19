use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

mod links_tests;
mod merge_tests;
mod scan_tests;
mod split_tests;
#[cfg(windows)]
mod unresolvable_output;

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

/// 单文件合并的便捷入口：写入一个输入文件后按主流程（扫描排除输出 → 事件入口合并）执行。
fn merge_single(root: &Path, file: &str, content: &str) -> String {
    write(&root.join(file), content);
    let output = root.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(())).unwrap();
    fs::read_to_string(&output).unwrap()
}

fn merge_to(root: &Path, recursive: bool, output: &Path) -> MergeStats {
    let entries = scan_markdown(root, recursive, Some(output), &Control::default()).unwrap();
    merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(())).unwrap()
}

fn set_created(path: &Path, seconds: u64) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    jchtools_file_core::fsutil::set_created_time(path, time)
        .unwrap_or_else(|error| panic!("设置创建时间失败：{}：{error}", path.display()));
}

fn source_bytes_under(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut rows: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        let bytes = fs::read(&path).unwrap();
        rows.push((
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            bytes,
        ));
    }
    rows.sort();
    rows
}

fn verify_split_output(source: &Path, out_dir: &Path, count: usize, limit: u64) {
    let names = split_names(
        &source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        count,
    );
    let mut joined: Vec<u8> = Vec::new();
    for name in &names {
        let chunk = fs::read(out_dir.join(name)).unwrap();
        assert!(
            u64::try_from(chunk.len()).unwrap() <= limit,
            "实际分片 {name} 为 {} 字节，超过 {limit} 字节硬限制（M-09）",
            chunk.len()
        );
        assert!(
            std::str::from_utf8(&chunk).is_ok(),
            "实际分片 {name} 切坏了 UTF-8 字符（M-10）"
        );
        joined.extend_from_slice(&chunk);
    }
    assert_eq!(
        joined,
        fs::read(source).unwrap(),
        "全部分片按编号顺序拼接必须与原文件完全一致（M-10）"
    );
}

fn manual_entry(path: PathBuf) -> MergeEntry {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    MergeEntry {
        rel: file_name.clone(),
        file_name,
        path,
    }
}

fn no_temp_files(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().to_string_lossy().into_owned();
            name.starts_with(".jchtools-md-out-").then_some(name)
        })
        .collect()
}

/// 在临时目录内以 FSCTL_SET_REPARSE_POINT 创建目录 junction（挂载点 reparse），
/// 不启动子进程、不依赖 mklink 外部程序；link 须已建空目录且 target 为绝对路径。
#[cfg(windows)]
fn make_junction(link: &Path, target: &Path) {
    use std::{
        io,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        System::IO::DeviceIoControl,
    };

    fs::create_dir_all(link).unwrap();
    let file = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)
        .unwrap();
    let print_text = jchtools_file_core::platform::display_path_text(&target.to_string_lossy());
    let print: Vec<u16> = print_text.encode_utf16().collect();
    let substitute: Vec<u16> = r"\??\"
        .encode_utf16()
        .chain(print.iter().copied())
        .collect();
    let substitute_len = u16::try_from(substitute.len() * 2).unwrap();
    let print_len = u16::try_from(print.len() * 2).unwrap();
    let mut data = Vec::new();
    data.extend(0xA000_0003u32.to_le_bytes()); // IO_REPARSE_TAG_MOUNT_POINT
    data.extend((8 + substitute_len + print_len + 4).to_le_bytes());
    data.extend(0u16.to_le_bytes()); // Reserved
    for offset in [0, substitute_len, substitute_len + 2, print_len] {
        data.extend(offset.to_le_bytes());
    }
    for value in substitute.into_iter().chain([0]).chain(print).chain([0]) {
        data.extend(value.to_le_bytes());
    }
    let mut returned = 0u32;
    // SAFETY: 有效本地目录句柄与完整挂载点缓冲区；同步调用不借用到返回以后。
    let success = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            0x0009_00a4, // FSCTL_SET_REPARSE_POINT
            data.as_ptr().cast(),
            u32::try_from(data.len()).unwrap(),
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(
        success,
        0,
        "创建真实 junction 失败：{}",
        io::Error::last_os_error()
    );
}

/// 给临时目录项打上非符号链接的 GUID reparse 标记（FILE_ATTRIBUTE_REPARSE_POINT），
/// 覆盖 walkdir MetadataExt 属性分支；不启动子进程、不改链接目标语义外的数据。
#[cfg(windows)]
fn mark_other_reparse(path: &Path) {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        System::IO::DeviceIoControl,
    };

    let handle = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .unwrap();
    let mut data = [0u8; 24];
    data[..4].copy_from_slice(&0x0000_0042u32.to_le_bytes());
    data[8..].copy_from_slice(&[
        0x18, 0x3e, 0xca, 0x84, 0x9b, 0xe8, 0x46, 0x42, 0x90, 0x34, 0xf2, 0x17, 0x27, 0x26, 0x68,
        0x1c,
    ]);
    let mut returned = 0u32;
    // SAFETY: 句柄在同步调用期间有效；输入是完整 GUID reparse 头，输出指针不保留。
    let success = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            0x0009_00a4,
            data.as_ptr().cast(),
            24,
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(
        success,
        0,
        "设置真实 reparse 夹具失败：{}",
        std::io::Error::last_os_error()
    );
}

// 覆盖 M-02/S-04（根是 junction：拒绝整个任务，不读取目标树；普通目录正常扫描）
#[cfg(windows)]
#[test]
fn scan_rejects_junction_root_and_accepts_real_directory() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("a.md"), "# 甲").unwrap();
    let link = dir.path().join("link");
    make_junction(&link, &real);
    let error = scan_markdown(&link, true, None, &Control::default())
        .expect_err("根是 junction 时必须拒绝任务");
    let text = format!("{error:#}");
    assert!(
        text.contains("链接") || text.contains("junction"),
        "错误信息须说明链接边界被拒绝：{text}"
    );
    // 正控：真实目录照常扫描（M-02 不因链接防护误伤普通目录）
    let entries = scan_markdown(&real, true, None, &Control::default()).unwrap();
    assert_eq!(entries.len(), 1, "普通目录必须正常扫描");
    fs::remove_dir(&link).unwrap();
}

// 覆盖 M-02/S-04（祖先 junction：所选根的访问路径经过链接边界时同样拒绝）
#[cfg(windows)]
#[test]
fn scan_rejects_junction_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir_all(real.join("sub")).unwrap();
    fs::write(real.join("sub").join("a.md"), "# 甲").unwrap();
    let link = dir.path().join("link");
    make_junction(&link, &real);
    let error = scan_markdown(&link.join("sub"), true, None, &Control::default())
        .expect_err("访问路径经过 junction 时必须拒绝任务");
    let text = format!("{error:#}");
    assert!(
        text.contains("链接") || text.contains("junction"),
        "错误信息须说明链接边界被拒绝：{text}"
    );
    fs::remove_dir(&link).unwrap();
}
// 覆盖 M-07（输出路径用「..」拼写时仍必须与普通拼写同口径排除本次输出）
#[test]
fn scan_excludes_output_written_with_dotdot_alias() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("a.md"), "# 甲");
    write(&root.join("merged.md"), "旧输出");
    let output = root.join("sub").join("..").join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
    assert_eq!(
        rels,
        vec!["a.md"],
        "「..」拼写的输出路径必须被排除（M-07）：{rels:?}"
    );
}

// 覆盖 M-07（输出路径用 `/` 分隔符拼写时仍必须被排除）
#[test]
fn scan_excludes_output_written_with_forward_slashes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("a.md"), "# 甲");
    write(&root.join("merged.md"), "旧输出");
    let output = PathBuf::from(format!("{}/merged.md", root.display()));
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
    assert_eq!(
        rels,
        vec!["a.md"],
        "分隔符变体拼写的输出必须被排除：{rels:?}"
    );
}

// 覆盖 M-07：扩展路径与普通路径指向同一输出，双向拼写均须排除输出并允许确认覆盖。
#[test]
fn merge_excludes_output_across_verbatim_path_spellings() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let ordinary = PathBuf::from(jchtools_file_core::platform::display_path_text(
        &canonical.to_string_lossy(),
    ));
    assert_ne!(canonical, ordinary, "Windows canonicalize 应产生扩展路径");
    let original = "# 原始正文\n";
    write(&ordinary.join("a.md"), original);
    for (root, output_dir) in [(&ordinary, &canonical), (&canonical, &ordinary)] {
        let output = output_dir.join("merged.md");
        fs::write(&output, "旧输出不得参与合并\n").unwrap();
        let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.rel.as_str())
                .collect::<Vec<_>>(),
            ["a.md"],
            "普通/扩展路径拼写不得把输出本身当作输入"
        );
        merge_markdown_with_events(&entries, &output, true, &Control::default(), &|_| Ok(()))
            .unwrap();
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            "# a.md\n\n## 原始正文\n"
        );
        assert_eq!(fs::read_to_string(ordinary.join("a.md")).unwrap(), original);
        assert_eq!(
            fs::read_dir(&ordinary).unwrap().count(),
            2,
            "不得残留临时文件"
        );
    }
}

// 覆盖 M-07：UNC 只比较路径文本，不访问网络共享；不同共享及不同文件不得误排除。
#[test]
fn output_path_identity_matches_verbatim_unc_without_network_access() {
    let ordinary = Path::new(r"\\server\share\docs\merged.md");
    let verbatim = Path::new(r"\\?\UNC\SERVER\SHARE\docs\merged.md");
    assert!(same_file_path(ordinary, verbatim));
    assert!(same_file_path(verbatim, ordinary));
    assert!(!same_file_path(
        ordinary,
        Path::new(r"\\?\UNC\server\other\docs\merged.md")
    ));
    assert!(!same_file_path(
        ordinary,
        Path::new(r"\\?\UNC\server\share\docs\source.md")
    ));
}

// 覆盖 M-07（输出与输入是同一实体的硬链接：扫描期拒绝任务，绝不进入覆盖确认，
// 更不得在确认覆盖后经输出名截断另一名字下的原始输入）
#[test]
fn merge_rejects_output_hardlinked_to_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let original = b"# \xe5\x8e\x9f\xe5\xa7\x8b\xe5\x86\x85\xe5\xae\xb9\n"; // "# 原始内容\n"
    fs::write(root.join("a.md"), original).unwrap();
    let output = root.join("out.md");
    fs::hard_link(root.join("a.md"), &output).unwrap();
    let error = scan_markdown(root, true, Some(&output), &Control::default())
        .expect_err("输出与输入是同一实体的硬链接：必须拒绝整个任务");
    assert!(
        format!("{error:#}").contains("同一个文件"),
        "错误信息须说明输出与输入是同一个文件：{error:#}"
    );
    assert_eq!(
        fs::read(root.join("a.md")).unwrap(),
        original,
        "原始输入字节必须原封不动"
    );
}

// 覆盖 M-08/M-11（回归：分片目标与输入是同一实体的硬链接时，确认覆盖经
// 临时文件 + rename 替换目录项，输入字节原封不动；修复前 `File::create`
// 直接截断共享 inode，把输入也清空，随后读取提前结束）
#[test]
fn split_overwrite_hardlinked_part_keeps_input_intact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let content = "# 拆分内容\n".repeat(64);
    let input = root.join("document.md");
    fs::write(&input, content.as_bytes()).unwrap();
    let plan = plan_splits(&input, 1024, &Control::default()).unwrap();
    let out_dir = root.join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let names = split_names("document.md", plan.bounds.len());
    // 预置的分片恰好是输入的硬链接（用户曾用其他工具硬链接过）。
    fs::hard_link(&input, out_dir.join(&names[0])).unwrap();
    let written = run_split(
        &input,
        &plan,
        &out_dir,
        true, // 用户已在界面确认覆盖既有分片
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(written, content.len() as u64, "写入字节应等于输入大小");
    assert_eq!(
        fs::read(&input).unwrap(),
        content.as_bytes(),
        "输入与分片曾是同一实体的硬链接：覆盖分片必须只替换目录项，输入字节原封不动（M-08）"
    );
    let mut rejoined = Vec::new();
    let mut index = 1u32;
    loop {
        let path = out_dir.join(format!("document_{index:03}.md"));
        let Ok(bytes) = fs::read(&path) else {
            break;
        };
        rejoined.extend_from_slice(&bytes);
        index += 1;
    }
    assert_eq!(
        rejoined,
        content.as_bytes(),
        "按编号拼接必须还原输入（M-10）"
    );
    let leftovers: Vec<_> = fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            name.to_ascii_lowercase().ends_with(".tmp").then_some(name)
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "成功路径不得残留临时文件：{leftovers:?}"
    );
}

// 覆盖 M-07（正常覆盖既有输出：确认后经临时文件原子替换，不留临时文件，输入不动）
#[test]
fn merge_atomic_overwrite_existing_output_leaves_no_temp() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a_before = b"# \xe7\x94\xb2\n".to_vec(); // "# 甲\n"
    let b_before = b"# \xe4\xb9\x99\n".to_vec(); // "# 乙\n"
    fs::write(root.join("a.md"), &a_before).unwrap();
    fs::write(root.join("b.md"), &b_before).unwrap();
    let output = root.join("merged.md");
    fs::write(&output, "旧输出").unwrap();
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    assert_eq!(entries.len(), 2);
    merge_markdown_with_events(&entries, &output, true, &Control::default(), &|_| Ok(())).unwrap();
    let text = fs::read_to_string(&output).unwrap();
    assert!(text.contains("# a.md") && text.contains("# b.md"), "{text}");
    assert!(
        !text.contains("旧输出"),
        "确认覆盖后旧内容必须被替换：{text}"
    );
    assert_eq!(
        fs::read(root.join("a.md")).unwrap(),
        a_before,
        "输入不得被改动"
    );
    assert_eq!(
        fs::read(root.join("b.md")).unwrap(),
        b_before,
        "输入不得被改动"
    );
    for entry in fs::read_dir(root).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".jchtools-md-out-"),
            "任务结束后不得残留临时文件：{name}"
        );
    }
}

// 覆盖 M-07（输出目标被目录占用：必须明确报错，不得留下临时文件或破坏该目录）
#[test]
fn merge_rename_failure_reports_and_cleans_temp() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("a.md"), "# 甲");
    let blocker = root.join("blocker.md");
    fs::create_dir(&blocker).unwrap();
    let entries = scan_markdown(root, true, Some(&blocker), &Control::default()).unwrap();
    assert_eq!(entries.len(), 1);
    let error =
        merge_markdown_with_events(&entries, &blocker, true, &Control::default(), &|_| Ok(()))
            .expect_err("输出目标被目录占用时必须报错");
    assert!(
        format!("{error:#}").contains("失败"),
        "错误信息须明确失败上下文：{error:#}"
    );
    assert!(blocker.is_dir(), "被占用的目录不得被破坏");
    for entry in fs::read_dir(root).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".jchtools-md-out-"),
            "失败收尾不得残留临时文件：{name}"
        );
    }
}

fn rows_for(rels: &[&str]) -> Vec<(SystemTime, MergeEntry)> {
    rels.iter()
        .map(|rel| {
            (
                SystemTime::UNIX_EPOCH,
                MergeEntry {
                    path: PathBuf::from(format!("/{rel}")),
                    rel: (*rel).to_string(),
                    file_name: rel.rsplit('/').next().unwrap().to_string(),
                },
            )
        })
        .collect()
}

fn rels_of(rows: &[(SystemTime, MergeEntry)]) -> Vec<String> {
    rows.iter().map(|(_, entry)| entry.rel.clone()).collect()
}

// 覆盖 M-03（自然排序对数值相等但写法不同的路径不构成全序：追加归一化文本决胜后，
// 任意初始枚举顺序必须得到同一最终顺序）
#[test]
fn sort_is_total_order_across_permutations() {
    // 1.md / 01.md / 001.md 数值段剥零比较全部相等——旧实现直接返回 Equal，
    // 顺序退化为枚举序。全部 6 种初始排列排序后必须得到同一结果。
    let permutations: Vec<Vec<&str>> = vec![
        vec!["1.md", "01.md", "001.md"],
        vec!["1.md", "001.md", "01.md"],
        vec!["01.md", "1.md", "001.md"],
        vec!["01.md", "001.md", "1.md"],
        vec!["001.md", "1.md", "01.md"],
        vec!["001.md", "01.md", "1.md"],
    ];
    let mut orders: Vec<Vec<String>> = Vec::new();
    for permutation in &permutations {
        let mut rows = rows_for(permutation);
        sort_rows(&mut rows);
        orders.push(rels_of(&rows));
    }
    for order in &orders[1..] {
        assert_eq!(
            order, &orders[0],
            "不同初始顺序必须得到同一最终顺序（M-03）"
        );
    }
    assert_eq!(
        orders[0],
        vec![
            "001.md".to_string(),
            "01.md".to_string(),
            "1.md".to_string()
        ],
        "决胜顺序必须确定（归一化文本字节序）"
    );
    // 混入数值不同的路径：数值比较仍优先于文本决胜
    let mut rows = rows_for(&["10.md", "9.md", "010.md", "009.md"]);
    sort_rows(&mut rows);
    assert_eq!(
        rels_of(&rows),
        vec![
            "009.md".to_string(),
            "9.md".to_string(),
            "010.md".to_string(),
            "10.md".to_string(),
        ],
        "数值序优先：9 < 10；同数值按归一化文本决胜：009 < 010、009 < 9"
    );
}

// 覆盖 M-03（同一创建时间的 1.md/01.md/001.md：端到端扫描顺序确定）
#[test]
fn scan_orders_equal_creation_times_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["1.md", "01.md", "001.md"] {
        write(&root.join(name), "x");
        jchtools_file_core::fsutil::set_created_time(
            &root.join(name),
            SystemTime::UNIX_EPOCH + Duration::from_secs(100),
        )
        .unwrap();
    }
    let output = root.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    assert_eq!(
        rels_of(
            &entries
                .into_iter()
                .map(|entry| (SystemTime::UNIX_EPOCH, entry))
                .collect::<Vec<_>>()
        ),
        vec![
            "001.md".to_string(),
            "01.md".to_string(),
            "1.md".to_string()
        ],
        "同创建时间必须按确定的第二排序键排出全序（M-03）"
    );
}

// 覆盖 M-05（Setext 判定要求下划线行紧跟「非空文本行」：*important* 是强调文本
// 不是列表（标记后无空格），其后的 === 必须转换为 ATX 二级标题）
#[test]
fn merge_converts_setext_after_emphasis_like_text() {
    let dir = tempfile::tempdir().unwrap();
    let text = merge_single(dir.path(), "emph.md", "*important*\n===\n");
    assert_eq!(
        text, "# emph.md\n\n## *important*\n",
        "强调文本行是普通文本，=== 下划线必须照常转换：{text:?}"
    );
}

// 覆盖 M-05（+name / -text 同为非列表文本：其后的 Setext 下划线必须转换）
#[test]
fn merge_converts_setext_after_plus_and_dash_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("plus.md"), "+name\n===\n");
    write(&root.join("dash.md"), "-text\n---\n");
    let output = root.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(())).unwrap();
    let text = fs::read_to_string(&output).unwrap();
    assert!(
        text.contains("## +name"),
        "+name 不是列表（标记后无空格），=== 必须转换：{text:?}"
    );
    assert!(
        text.contains("### -text"),
        "-text 不是列表（标记后无空格），--- 必须转换：{text:?}"
    );
}

// 覆盖 M-05/M-06（真列表与围栏内部不因新判定被误转换）
#[test]
fn merge_keeps_real_list_and_fence_interior_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("list.md"), "- 真列表项\n\n---\n");
    let text_list = {
        let output = root.join("merged.md");
        let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
        merge_markdown_with_events(&entries, &output, false, &Control::default(), &|_| Ok(()))
            .unwrap();
        fs::read_to_string(&output).unwrap()
    };
    assert!(
        text_list.contains("- 真列表项") && text_list.contains("\n---\n"),
        "真列表与 thematic break 保持原样：{text_list:?}"
    );
    assert!(
        !text_list.contains("### "),
        "真列表后的 --- 不是 Setext：{text_list:?}"
    );

    let dir2 = tempfile::tempdir().unwrap();
    let text_fence = merge_single(dir2.path(), "fence.md", "```\n*important*\n===\n```\n");
    assert_eq!(
        text_fence, "# fence.md\n\n```\n*important*\n===\n```\n",
        "围栏代码块内部的相同文本必须原样（M-06）：{text_fence:?}"
    );
}

// 覆盖 U-03/U-12（单文件任务：FileStarted 发出时完成计数不得把当前文件算进去，
// 事件序列必须是 Started → Completed）
#[test]
fn merge_events_started_before_completed_single_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("a.md"), "# 甲\n");
    let output = root.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    assert_eq!(entries.len(), 1);
    let completed = std::cell::Cell::new(0usize);
    let seen = std::cell::RefCell::new(Vec::new());
    merge_markdown_with_events(&entries, &output, false, &Control::default(), &|event| {
        match event {
            MdProgress::FileStarted(index, total) => {
                assert_eq!((index, total), (1, 1));
                assert_eq!(
                    completed.get(),
                    index - 1,
                    "FileStarted 发出时完成计数不得已包含当前文件（单文件开局不得显示 1/1）"
                );
            }
            MdProgress::FileCompleted(index, _total) => {
                completed.set(index);
            }
        }
        seen.borrow_mut().push(event);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        seen.into_inner(),
        vec![
            MdProgress::FileStarted(1, 1),
            MdProgress::FileCompleted(1, 1)
        ],
        "事件序列必须先 Started 后 Completed"
    );
    assert_eq!(completed.into_inner(), 1, "任务完成后完成计数必须达到总数");
}

// 覆盖 U-12（合并：第 1 个文件完成后取消，第 2 个文件不得开始，输出不落盘）
#[test]
fn merge_stop_between_files_never_starts_next() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("a.md"), "# 甲\n");
    write(&root.join("b.md"), "# 乙\n");
    let output = root.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    assert_eq!(entries.len(), 2);
    let control = Control::default();
    let seen = std::cell::RefCell::new(Vec::new());
    let error = merge_markdown_with_events(&entries, &output, false, &control, &|event| {
        seen.borrow_mut().push(event);
        if event == MdProgress::FileCompleted(1, 2) {
            control.cancel();
        }
        Ok(())
    })
    .expect_err("完成后取消必须中止任务");
    assert!(
        format!("{error:#}").contains("取消"),
        "取消必须以明确错误收尾：{error:#}"
    );
    assert!(
        !seen.borrow().contains(&MdProgress::FileStarted(2, 2)),
        "取消后不得开始下一个输入：{:?}",
        seen.borrow()
    );
    assert!(!output.exists(), "中止的合并不得留下半成品输出");
}

// 覆盖 M-07/U-12：最后一个文件完成回调收到取消时，正式提交前仍须停止，保护旧输出。
#[test]
fn merge_cancelled_on_final_completion_keeps_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("a.md"), "# 甲\n");
    let output = root.join("merged.md");
    let original = b"existing output";
    fs::write(&output, original).unwrap();
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    let control = Control::default();
    let error = merge_markdown_with_events(&entries, &output, true, &control, &|event| {
        if event == MdProgress::FileCompleted(1, 1) {
            control.cancel();
        }
        Ok(())
    })
    .expect_err("正式提交前取消必须停止合并");
    assert!(format!("{error:#}").contains("取消"), "{error:#}");
    assert_eq!(fs::read(&output).unwrap(), original, "取消不得覆盖旧输出");
    assert_eq!(fs::read(root.join("a.md")).unwrap(), "# 甲\n".as_bytes());
    for entry in fs::read_dir(root).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".jchtools-md-out-"),
            "取消收尾不得残留临时文件：{name}"
        );
    }
}

// 覆盖 M-04/M-05：一至三格缩进的列表和引用仍是块结构，不得误改成 Setext 标题。
#[test]
fn merge_keeps_indented_block_starts_untouched() {
    for indent in 1..=3 {
        for block in [
            "- 列表项",
            "* 列表项",
            "+ 列表项",
            "> 引用",
            "1. 列表项",
            "1) 列表项",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let source = format!("{}{block}\n---\n", " ".repeat(indent));
            let text = merge_single(dir.path(), "block.md", &source);
            assert_eq!(
                text,
                format!("# block.md\n\n{source}"),
                "缩进块结构不得转换成标题：{source:?}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let spaces = " ".repeat(indent);
        let source = format!("{spaces}普通文本\n===\n");
        let text = merge_single(dir.path(), "text.md", &source);
        assert_eq!(
            text,
            format!("# text.md\n\n{spaces}## 普通文本\n"),
            "缩进普通文本的 Setext 转换必须保留"
        );
    }
}

// 覆盖 U-12（合并文件内检查点：取消后在 512 行检查点停下，不开始下一输入、不留半成品）
#[test]
fn merge_cancel_inside_file_stops_before_next_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let content = "x\n".repeat(600);
    write(&root.join("big.md"), &content);
    write(&root.join("small.md"), "# 小\n");
    set_created(&root.join("big.md"), 100);
    set_created(&root.join("small.md"), 200);
    let output = root.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    assert_eq!(entries.len(), 2);
    let control = Control::default();
    let seen = std::cell::RefCell::new(Vec::new());
    let error = merge_markdown_with_events(&entries, &output, false, &control, &|event| {
        seen.borrow_mut().push(event);
        if matches!(event, MdProgress::FileStarted(..)) {
            control.cancel();
        }
        Ok(())
    })
    .expect_err("文件内检查点必须响应取消");
    assert!(format!("{error:#}").contains("取消"), "{error:#}");
    assert!(
        !seen.borrow().contains(&MdProgress::FileStarted(2, 2)),
        "取消后不得开始下一个输入：{:?}",
        seen.borrow()
    );
    assert!(!output.exists(), "中止的合并不得留下半成品输出");
    assert_eq!(fs::read_to_string(root.join("big.md")).unwrap(), content);
    assert!(
        no_temp_files(root).is_empty(),
        "中止须清理临时文件：{:?}",
        no_temp_files(root)
    );
}

// 覆盖 U-03/U-12（拆分的事件序列：Started → Completed 成对出现，完成计数由 Completed 驱动）
#[test]
fn split_events_started_before_completed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("doc.md"), "0123456789");
    let plan = plan_splits(&root.join("doc.md"), 5, &Control::default()).unwrap();
    assert_eq!(plan.bounds.len(), 2);
    let out_dir = root.join("parts");
    let completed = std::cell::Cell::new(0usize);
    let seen = std::cell::RefCell::new(Vec::new());
    run_split_with_events(
        &root.join("doc.md"),
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|event| {
            match event {
                MdProgress::FileStarted(index, total) => {
                    assert_eq!(total, 2);
                    assert_eq!(
                        index,
                        completed.get() + 1,
                        "FileStarted 发出时完成计数不得已包含当前分片"
                    );
                }
                MdProgress::FileCompleted(index, _total) => {
                    completed.set(index);
                }
            }
            seen.borrow_mut().push(event);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        seen.into_inner(),
        vec![
            MdProgress::FileStarted(1, 2),
            MdProgress::FileCompleted(1, 2),
            MdProgress::FileStarted(2, 2),
            MdProgress::FileCompleted(2, 2),
        ],
        "每个分片必须先 Started 后 Completed"
    );
    assert_eq!(completed.into_inner(), 2);
}

// 覆盖 U-12（拆分：第 1 片完成后取消，第 2 片不得开始）
#[test]
fn split_stop_between_parts_never_starts_next() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("doc.md"), "0123456789");
    let plan = plan_splits(&root.join("doc.md"), 5, &Control::default()).unwrap();
    assert_eq!(plan.bounds.len(), 2);
    let out_dir = root.join("parts");
    let control = Control::default();
    let seen = std::cell::RefCell::new(Vec::new());
    let error = run_split_with_events(
        &root.join("doc.md"),
        &plan,
        &out_dir,
        false,
        &control,
        &|event| {
            seen.borrow_mut().push(event);
            if event == MdProgress::FileCompleted(1, 2) {
                control.cancel();
            }
            Ok(())
        },
    )
    .expect_err("完成后取消必须中止任务");
    assert!(
        format!("{error:#}").contains("取消"),
        "取消必须以明确错误收尾：{error:#}"
    );
    assert!(
        !seen.borrow().contains(&MdProgress::FileStarted(2, 2)),
        "取消后不得开始下一分片：{:?}",
        seen.borrow()
    );
    assert!(
        !out_dir.join("doc_002.md").exists(),
        "取消后不得写出后续分片"
    );
}

// 覆盖 U-12（拆分复制循环检查点：Started 回调取消后在复制循环停下，不落盘分片）
#[test]
fn split_cancel_at_part_start_stops_copy_loop() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let content = "a".repeat(600 * 1024);
    write(&root.join("big.md"), &content);
    let plan = plan_splits(&root.join("big.md"), 1024 * 1024, &Control::default()).unwrap();
    assert_eq!(plan.bounds.len(), 1);
    let out_dir = root.join("parts");
    let control = Control::default();
    let seen = std::cell::RefCell::new(Vec::new());
    let error = run_split_with_events(
        &root.join("big.md"),
        &plan,
        &out_dir,
        false,
        &control,
        &|event| {
            seen.borrow_mut().push(event);
            if matches!(event, MdProgress::FileStarted(..)) {
                control.cancel();
            }
            Ok(())
        },
    )
    .expect_err("复制循环检查点必须响应取消");
    assert!(format!("{error:#}").contains("取消"), "{error:#}");
    assert!(
        !seen.borrow().contains(&MdProgress::FileCompleted(1, 1)),
        "取消后不得发出完成事件：{:?}",
        seen.borrow()
    );
    assert!(!out_dir.join("big_001.md").exists(), "取消的分片不得落盘");
    assert!(
        no_temp_files(&out_dir).is_empty(),
        "取消须清理临时文件：{:?}",
        no_temp_files(&out_dir)
    );
    assert_eq!(fs::read_to_string(root.join("big.md")).unwrap(), content);
}

// 覆盖 U-12：超长无换行行按读取块响应取消，不能整行读完才停止。
#[test]
fn merge_cancel_inside_long_line_stops_before_completion() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let content = "x".repeat(2 * 1024 * 1024);
    write(&root.join("long.md"), &content);
    let output = root.join("merged.md");
    let entries = scan_markdown(root, true, Some(&output), &Control::default()).unwrap();
    let control = Control::default();
    let error = merge_markdown_with_events(&entries, &output, false, &control, &|event| {
        if matches!(event, MdProgress::FileStarted(..)) {
            control.cancel();
        }
        Ok(())
    })
    .expect_err("长行读取块检查点必须响应取消");
    assert!(format!("{error:#}").contains("取消"), "{error:#}");
    assert!(!output.exists(), "取消不得落盘输出");
    assert_eq!(fs::read(root.join("long.md")).unwrap(), content.as_bytes());
    assert!(
        no_temp_files(root).is_empty(),
        "取消须清理临时文件：{:?}",
        no_temp_files(root)
    );
}
