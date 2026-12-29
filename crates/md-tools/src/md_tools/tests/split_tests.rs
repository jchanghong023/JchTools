use super::{no_temp_files, verify_split_output};
use crate::md_tools::{
    plan_splits, run_split, run_split_with_events, split_names, MdProgress, SplitPlan,
};
use anyhow::anyhow;
use jchtools_file_core::control::Control;
use std::fs;

// 覆盖 M-08/M-09（KB/MB 换算与硬限制：每片 ≤ 限制）
#[test]
fn split_respects_kb_and_mb_limits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut text = String::new();
    while text.len() < 3500 {
        text.push_str("中English混合内容2026！\n");
    }
    fs::write(root.join("doc.md"), &text).unwrap();
    let out_dir = root.join("parts");
    let plan = plan_splits(&root.join("doc.md"), 1024, &Control::default()).unwrap();
    assert!(plan.bounds.len() >= 3, "3500 字节按 1KB 至少 3 片");
    run_split(
        &root.join("doc.md"),
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    let mut prev = 0u64;
    for bound in &plan.bounds {
        assert!(
            *bound - prev <= 1024,
            "分片 {} 字节超过 1KB 限制",
            *bound - prev
        );
        prev = *bound;
    }
    verify_split_output(&root.join("doc.md"), &out_dir, plan.bounds.len(), 1024);
    let plan_mb = plan_splits(&root.join("doc.md"), 1024 * 1024, &Control::default()).unwrap();
    assert_eq!(plan_mb.bounds.len(), 1, "3.5KB 文件在 1MB 限制下应为 1 片");
    let out_mb = root.join("parts-mb");
    run_split(
        &root.join("doc.md"),
        &plan_mb,
        &out_mb,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    verify_split_output(&root.join("doc.md"), &out_mb, 1, 1024 * 1024);
}

// 覆盖 M-10（中文与 Emoji 不被切坏；分片顺序拼接无损还原）
#[test]
fn split_never_breaks_multibyte_and_rejoins_losslessly() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut text = String::new();
    while text.len() < 2000 {
        text.push_str("中文内容测试🎉🚀dato混合🌈正文段落。\n");
    }
    fs::write(root.join("emoji.md"), &text).unwrap();
    let bytes = fs::read(root.join("emoji.md")).unwrap();
    for limit in [7_u64, 13, 64, 100] {
        let out_dir = root.join(format!("parts-{limit}"));
        let plan = plan_splits(&root.join("emoji.md"), limit, &Control::default()).unwrap();
        assert!(!plan.bounds.is_empty());
        run_split(
            &root.join("emoji.md"),
            &plan,
            &out_dir,
            false,
            &Control::default(),
            &|_, _| Ok(()),
        )
        .unwrap();
        for (index, end) in plan.bounds.iter().enumerate() {
            let start = if index == 0 {
                0
            } else {
                plan.bounds[index - 1]
            };
            let size = usize::try_from(end - start).unwrap();
            assert!(
                u64::try_from(size).unwrap() <= limit,
                "第 {} 片 {} 字节超过限制 {}",
                index + 1,
                size,
                limit
            );
            let chunk = &bytes[usize::try_from(start).unwrap()..usize::try_from(*end).unwrap()];
            assert!(
                std::str::from_utf8(chunk).is_ok(),
                "第 {} 片切坏了多字节字符",
                index + 1
            );
        }
        verify_split_output(&root.join("emoji.md"), &out_dir, plan.bounds.len(), limit);
    }
}

// 覆盖 M-10（极小限制：ASCII 可以按 1 字节切；限制小于最大字符字节数时报错不产出）
#[test]
fn split_tiny_limit_ascii_ok_and_too_small_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("ascii.md"), "abcdefghij").unwrap();
    let plan = plan_splits(&root.join("ascii.md"), 1, &Control::default()).unwrap();
    assert_eq!(plan.bounds.len(), 10, "ASCII 每字节都是边界");
    let out_dir = root.join("parts");
    run_split(
        &root.join("ascii.md"),
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    verify_split_output(&root.join("ascii.md"), &out_dir, 10, 1);
    fs::write(root.join("cn.md"), "中文内容").unwrap();
    let error = plan_splits(&root.join("cn.md"), 1, &Control::default())
        .expect_err("限制小于单字符字节数必须报错");
    assert!(
        format!("{error:#}").contains("无法在字符边界分片"),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(root.join("cn.md")).unwrap(), "中文内容");
    assert_eq!(
        fs::read_dir(root).unwrap().count(),
        3,
        "计划失败不得在输入目录新增条目（ascii.md/cn.md/parts）"
    );
}

// 覆盖 M-11（三位编号起步；超过 999 自动扩宽且排序正确、不重名）
#[test]
fn split_names_use_three_digits_and_widen_beyond_999() {
    let names = split_names("document.md", 5);
    assert_eq!(
        names,
        [
            "document_001.md",
            "document_002.md",
            "document_003.md",
            "document_004.md",
            "document_005.md"
        ],
        "至少三位编号"
    );
    let big = split_names("document.md", 1200);
    assert_eq!(big.len(), 1200);
    assert_eq!(big[0], "document_0001.md", "超过 999 时统一四位宽度");
    assert_eq!(big[999], "document_1000.md");
    assert_eq!(big[1199], "document_1200.md");
    let mut sorted = big.clone();
    sorted.sort();
    assert_eq!(sorted, big, "文件名字典序与编号数值序一致（排序正确）");
    let unique: std::collections::HashSet<_> = big.iter().collect();
    assert_eq!(unique.len(), big.len(), "互不重名");
    assert_eq!(
        split_names("document.md", 999).last().unwrap(),
        "document_999.md"
    );
    assert_eq!(
        split_names("document.md", 1000).first().unwrap(),
        "document_0001.md"
    );
}

// 无扩展名、多点名与裸扩展名的分片命名；总数为零时无名。
#[test]
fn split_names_stem_cases() {
    assert_eq!(
        split_names("document", 2),
        ["document_001.md", "document_002.md"]
    );
    assert_eq!(split_names("a.b.md", 1), ["a.b_001.md"]);
    assert_eq!(split_names(".md", 1), ["_001.md"]);
    assert!(split_names("document.md", 0).is_empty());
}

// 覆盖 M-11（实际写出 >999 片：命名与排序落地）
#[test]
fn split_many_parts_on_disk_sorted_correctly() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let content = "0123456789abcdefghij";
    let mut text = String::new();
    while text.len() < 12_000 {
        text.push_str(content);
    }
    fs::write(root.join("document.md"), &text).unwrap();
    let out_dir = root.join("parts");
    let plan = plan_splits(&root.join("document.md"), 10, &Control::default()).unwrap();
    assert!(plan.bounds.len() > 999, "应有超过 999 片");
    run_split(
        &root.join("document.md"),
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    let mut names: Vec<String> = fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let expected: Vec<String> = split_names("document.md", plan.bounds.len());
    assert_eq!(names, expected, "磁盘文件名与预期一致（四位宽度统一）");
    verify_split_output(&root.join("document.md"), &out_dir, plan.bounds.len(), 10);
}

// 覆盖 M-11（已存在同名分片：写入前检测；未确认覆盖时拒绝写入）
#[test]
fn split_conflict_scan_honors_stop_before_offering_overwrite() {
    use crate::md_tools::conflicting_outputs;
    let dir = tempfile::tempdir().unwrap();
    let name = "doc_001.md";
    fs::write(dir.path().join(name), "已有分片").unwrap();
    let control = Control::default();
    control.cancel();
    let error = conflicting_outputs(dir.path(), &[name.into()], &control).unwrap_err();
    assert!(format!("{error:#}").contains("取消"));
    assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), "已有分片");
}

#[test]
fn split_checks_resolved_input_entry_not_just_its_selected_name() {
    use crate::md_tools::split::protect_split_input;
    let dir = tempfile::tempdir().unwrap();
    let linked = dir.path().join("doc.md");
    let target = dir.path().join("doc_001.md");
    let unrelated = dir.path().join("doc_002.md");
    fs::write(&target, "原件不可被分片替换").unwrap();
    fs::write(&unrelated, "普通冲突").unwrap();
    let resolve = |path: &std::path::Path| {
        if path == linked { Ok(target.clone()) } else { path.canonicalize().map(|_| path.to_path_buf()) }
    };
    let error = protect_split_input(&linked, std::slice::from_ref(&target), &Control::default(), resolve)
        .expect_err("覆盖将替换所选链接指向的目录项");
    assert!(format!("{error:#}").contains("doc_001.md"));
    protect_split_input(&linked, &[unrelated], &Control::default(), resolve).unwrap();
    assert_eq!(fs::read_to_string(target).unwrap(), "原件不可被分片替换");
}

#[test]
fn split_detects_conflicts_and_refuses_without_confirmation() {
    use crate::md_tools::conflicting_outputs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("doc.md"), "0123456789").unwrap();
    let out_dir = root.join("parts");
    fs::create_dir_all(&out_dir).unwrap();
    let existing = out_dir.join("doc_002.md");
    fs::write(&existing, "旧内容").unwrap();
    let names = split_names("doc.md", 2);
    let hits = conflicting_outputs(&out_dir, &names, &Control::default()).unwrap();
    assert_eq!(hits, [existing.clone()], "写入前检测到第二片冲突");
    let plan = plan_splits(&root.join("doc.md"), 5, &Control::default()).unwrap();
    let error = run_split(
        &root.join("doc.md"),
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .expect_err("未确认覆盖必须拒绝");
    assert!(error.to_string().contains("未确认覆盖"), "{error:#}");
    assert_eq!(
        fs::read_to_string(&existing).unwrap(),
        "旧内容",
        "不得破坏已有文件"
    );
    assert!(
        !out_dir.join("doc_001.md").exists(),
        "后续分片有冲突时，连无冲突的第一片也不得写出"
    );
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 1);
    run_split(
        &root.join("doc.md"),
        &plan,
        &out_dir,
        true,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&existing).unwrap(),
        "56789",
        "确认后正常覆盖"
    );
    verify_split_output(&root.join("doc.md"), &out_dir, 2, 5);
}

#[test]
fn split_only_replaces_preflight_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("doc.md");
    fs::write(&input, "abcdef").unwrap();
    let first = dir.path().join("doc_001.md");
    let second = dir.path().join("doc_002.md");
    fs::write(&first, "旧分片").unwrap();
    let control = Control::default();
    let plan = plan_splits(&input, 3, &control).unwrap();
    let prepared =
        crate::md_tools::PreparedSplit::inspect(&input, plan, dir.path(), &control).unwrap();
    assert_eq!(prepared.conflicts(), std::slice::from_ref(&first));
    fs::write(&second, "确认期间新增").unwrap();
    assert!(prepared.run(true, &control, &|_| Ok(())).is_err());
    assert_eq!(fs::read(first).unwrap(), b"abc");
    assert_eq!(fs::read_to_string(second).unwrap(), "确认期间新增");
    assert!(no_temp_files(dir.path()).is_empty());
}

#[test]
fn split_preserves_unconfirmed_part_created_during_copy() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("doc.md");
    fs::write(&input, "abc").unwrap();
    let control = Control::default();
    let plan = plan_splits(&input, 3, &control).unwrap();
    let target = dir.path().join("doc_001.md");
    let result = run_split(&input, &plan, dir.path(), false, &control, &|_, _| {
        fs::write(&target, "其他任务")?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(target).unwrap(), "其他任务");
    assert!(no_temp_files(dir.path()).is_empty());
}

#[test]
fn split_rejects_backwards_bounds_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("doc.md");
    fs::write(&input, "abcdef").unwrap();
    let plan = SplitPlan {
        bounds: vec![3, 2, 6],
        limit: 4,
    };
    let out = dir.path().join("parts");
    assert!(
        run_split(&input, &plan, &out, false, &Control::default(), &|_, _| Ok(
            ()
        ))
        .is_err()
    );
    assert!(!out.join("doc_001.md").exists());
}

// 覆盖 M-10（原文件不修改、不删除）
#[test]
fn split_keeps_source_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("doc.md"), "保留原样，不修改、不删除。").unwrap();
    let before = fs::read(root.join("doc.md")).unwrap();
    let out_dir = root.join("parts");
    let plan = plan_splits(&root.join("doc.md"), 8, &Control::default()).unwrap();
    run_split(
        &root.join("doc.md"),
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(
        fs::read(root.join("doc.md")).unwrap(),
        before,
        "拆分不得改动原文件"
    );
    verify_split_output(&root.join("doc.md"), &out_dir, plan.bounds.len(), 8);
}

// 覆盖 H-02/U-12/M-10：拆分规划响应停止，不创建任何分片或修改输入。
#[test]
fn split_plan_honors_cancelled_control_before_planning() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("doc.md");
    fs::write(&input, "中文🎉正文\n").unwrap();
    let control = Control::default();
    control.cancel();
    let error = plan_splits(&input, 4, &control).expect_err("拆分规划阶段必须响应停止");
    assert!(format!("{error:#}").contains("取消"), "{error:#}");
    assert_eq!(fs::read_to_string(&input).unwrap(), "中文🎉正文\n");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

// 零限制直接拒绝；不存在的输入明确报错；空文件规划零片且写出零字节。
#[test]
fn split_plan_zero_missing_and_empty_cases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("doc.md"), "0123456789").unwrap();
    let error =
        plan_splits(&root.join("doc.md"), 0, &Control::default()).expect_err("零限制必须拒绝");
    assert!(format!("{error:#}").contains("大于 0"), "{error:#}");

    let error = plan_splits(&root.join("gone.md"), 10, &Control::default())
        .expect_err("不存在的输入必须报错");
    assert!(
        format!("{error:#}").contains("读取输入文件属性失败"),
        "{error:#}"
    );

    fs::write(root.join("empty.md"), "").unwrap();
    let plan = plan_splits(&root.join("empty.md"), 10, &Control::default()).unwrap();
    assert!(plan.bounds.is_empty());
    assert_eq!(plan.limit, 10);
    let out_dir = root.join("parts");
    let written = run_split(
        &root.join("empty.md"),
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(written, 0);
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 0);
}

// 恰等于上限为一片；每 512 个边界的规划检查点在成功路径同样执行。
#[test]
fn split_plan_exact_limit_and_many_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("exact.md"), "0123456789").unwrap();
    let plan = plan_splits(&root.join("exact.md"), 10, &Control::default()).unwrap();
    assert_eq!(plan.bounds, [10]);

    let many = "a".repeat(600);
    fs::write(root.join("many.md"), &many).unwrap();
    let plan = plan_splits(&root.join("many.md"), 1, &Control::default()).unwrap();
    assert_eq!(plan.bounds.len(), 600);
    assert_eq!(plan.bounds.first(), Some(&1));
    assert_eq!(plan.bounds.last(), Some(&600));
}

// 全为 UTF-8 连续字节的非法序列按单字节推进规划，拼接仍无损还原。
#[test]
fn split_plan_invalid_continuation_bytes_advances_one_byte() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let content = [0x80u8; 16];
    fs::write(root.join("raw.md"), content).unwrap();
    let plan = plan_splits(&root.join("raw.md"), 4, &Control::default()).unwrap();
    assert_eq!(
        plan.bounds,
        (1..=12).chain([16]).collect::<Vec<u64>>(),
        "每次回退一字节推进，直到最后不足上限的尾片一次收齐"
    );
    let out_dir = root.join("parts");
    let written = run_split(
        &root.join("raw.md"),
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(written, 16);
    let mut joined = Vec::new();
    for name in split_names("raw.md", plan.bounds.len()) {
        joined.extend_from_slice(&fs::read(out_dir.join(name)).unwrap());
    }
    assert_eq!(joined, content);
}

// 规划后输入被删除：写出阶段打开输入即明确失败，不产生分片。
#[test]
fn split_missing_input_at_write_stage_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("doc.md");
    fs::write(&input, "0123456789").unwrap();
    let plan = plan_splits(&input, 5, &Control::default()).unwrap();
    fs::remove_file(&input).unwrap();
    let out_dir = root.join("parts");
    let error = run_split(
        &input,
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .expect_err("输入消失必须报错");
    assert!(
        format!("{error:#}").contains("打开输入文件失败"),
        "{error:#}"
    );
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 0);
    assert!(
        no_temp_files(&out_dir).is_empty(),
        "{:?}",
        no_temp_files(&out_dir)
    );
}

// 手工计划越界（终点超过文件长度）：复制读到文件尾即报错，不落盘半片。
#[test]
fn split_plan_beyond_eof_fails_without_part() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("doc.md");
    fs::write(&input, "0123456789").unwrap();
    let plan = SplitPlan {
        bounds: vec![12],
        limit: 12,
    };
    let out_dir = root.join("parts");
    let error = run_split(
        &input,
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .expect_err("越界计划必须在读完文件后报错");
    assert!(format!("{error:#}").contains("意外结束"), "{error:#}");
    assert!(!out_dir.join("doc_001.md").exists());
    assert!(
        no_temp_files(&out_dir).is_empty(),
        "{:?}",
        no_temp_files(&out_dir)
    );
    assert_eq!(fs::read_to_string(&input).unwrap(), "0123456789");
}

// 分片目标被目录占用：rename 发布失败时明确报错，目录与输入不动，无临时残留。
#[test]
fn split_rename_onto_directory_fails_and_cleans_temp() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("doc.md");
    fs::write(&input, "0123456789").unwrap();
    let plan = plan_splits(&input, 10, &Control::default()).unwrap();
    let out_dir = root.join("parts");
    fs::create_dir_all(out_dir.join("doc_001.md")).unwrap();
    let error = run_split(
        &input,
        &plan,
        &out_dir,
        true,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .expect_err("目标被目录占用时 rename 必须报错");
    assert!(format!("{error:#}").contains("落盘失败"), "{error:#}");
    assert!(out_dir.join("doc_001.md").is_dir());
    assert!(
        no_temp_files(&out_dir).is_empty(),
        "{:?}",
        no_temp_files(&out_dir)
    );
    assert_eq!(fs::read_to_string(&input).unwrap(), "0123456789");
}

// 输出目录父路径是文件时明确报错。
#[test]
fn split_out_dir_under_file_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("doc.md");
    fs::write(&input, "0123456789").unwrap();
    fs::write(root.join("blocker"), "占用").unwrap();
    let plan = plan_splits(&input, 5, &Control::default()).unwrap();
    let out_dir = root.join("blocker").join("parts");
    let error = run_split(
        &input,
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .expect_err("输出父路径是文件必须报错");
    assert!(
        format!("{error:#}").contains("创建输出目录失败"),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(root.join("blocker")).unwrap(), "占用");
}

// run_split 兼容入口只转发 FileStarted 给 on_part（每片一次、序号与总数正确）。
#[test]
fn split_run_split_forwards_only_started_events() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("doc.md");
    fs::write(&input, "0123456789").unwrap();
    let plan = plan_splits(&input, 4, &Control::default()).unwrap();
    let seen = std::cell::RefCell::new(Vec::new());
    let written = run_split(
        &input,
        &plan,
        &root.join("parts"),
        false,
        &Control::default(),
        &|index, total| {
            seen.borrow_mut().push((index, total));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(written, 10);
    assert_eq!(
        seen.into_inner(),
        vec![(1, 3), (2, 3), (3, 3)],
        "on_part 只在每片开始时调用且总数正确"
    );
}

// on_part 回调失败向上传播且不写出当前分片。
#[test]
fn split_on_part_error_aborts_before_first_part() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("doc.md");
    fs::write(&input, "0123456789").unwrap();
    let plan = plan_splits(&input, 5, &Control::default()).unwrap();
    let out_dir = root.join("parts");
    let error = run_split(
        &input,
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Err(anyhow!("分片回调失败")),
    )
    .expect_err("回调失败必须中止拆分");
    assert!(format!("{error:#}").contains("分片回调失败"), "{error:#}");
    assert!(!out_dir.join("doc_001.md").exists());
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 0);
    assert_eq!(fs::read_to_string(&input).unwrap(), "0123456789");
}

// 事件入口的 FileCompleted 回调失败同样中止后续分片（首片已落盘、次片不开始）。
#[test]
fn split_completed_event_error_stops_before_next_part() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("doc.md");
    fs::write(&input, "0123456789").unwrap();
    let plan = plan_splits(&input, 5, &Control::default()).unwrap();
    let out_dir = root.join("parts");
    let error = run_split_with_events(
        &input,
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|event| {
            if event == MdProgress::FileCompleted(1, 2) {
                Err(anyhow!("完成回调失败"))
            } else {
                Ok(())
            }
        },
    )
    .expect_err("完成回调失败必须中止拆分");
    assert!(format!("{error:#}").contains("完成回调失败"), "{error:#}");
    assert_eq!(
        fs::read_to_string(out_dir.join("doc_001.md")).unwrap(),
        "01234"
    );
    assert!(!out_dir.join("doc_002.md").exists());
}

// 以目录冒充输入文件：定位或读取阶段明确报错，不写出分片。
#[test]
fn split_directory_input_fails_without_part() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fake = root.join("doc.md");
    fs::create_dir(&fake).unwrap();
    let plan = SplitPlan {
        bounds: vec![5],
        limit: 5,
    };
    let out_dir = root.join("parts");
    let error = run_split(
        &fake,
        &plan,
        &out_dir,
        false,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .expect_err("目录作为输入必须报错");
    let text = format!("{error:#}");
    assert!(
        text.contains("打开输入文件失败")
            || text.contains("定位输入失败")
            || text.contains("读取输入文件失败"),
        "{text}"
    );
    assert!(!out_dir.join("doc_001.md").exists());
    assert!(
        no_temp_files(&out_dir).is_empty(),
        "{:?}",
        no_temp_files(&out_dir)
    );
    assert!(fake.is_dir());
}

// 手工计划中相邻边界相等时该片为空文件，总写入字节仍等于输入长度。
#[test]
fn split_zero_length_part_from_equal_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("doc.md");
    fs::write(&input, "0123456789").unwrap();
    let plan = SplitPlan {
        bounds: vec![5, 5, 10],
        limit: 10,
    };
    let out_dir = root.join("parts");
    let written = run_split(
        &input,
        &plan,
        &out_dir,
        true,
        &Control::default(),
        &|_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(written, 10);
    assert_eq!(
        fs::read_to_string(out_dir.join("doc_001.md")).unwrap(),
        "01234"
    );
    assert_eq!(fs::read(out_dir.join("doc_002.md")).unwrap(), b"");
    assert_eq!(
        fs::read_to_string(out_dir.join("doc_003.md")).unwrap(),
        "56789"
    );
}
