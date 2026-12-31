//! 隔离业务 UT：不创建窗口、不驱动 Slint 回调、不访问网络/子进程/真实状态目录。
//! 只断言无窗口依赖的纯函数与临时任务库查询；外部 crate 的行为不在此重复测试。
use super::codeagent::format_last_check;
use super::convert::parse_validate_timeout_secs;
use super::fail_list::query_fail_page;
use super::plan::{classify_plan_snapshot, PlanReadyState};
use super::rules::{hint_for, parse_capacity, rule_visible, specs};
use super::run::Entry;
use super::scheduled_tasks::{log_text, positive, timestamp};
use super::snap_ocr::{
    format_copy_kb, missing_snap_probe_pipe, normalize_recorded_primary_key, parse_copy_kb,
};
use super::theme;
use super::*;
use jchtools_file_core::config::{DeleteMode, KeepPolicy};
use jchtools_scheduled_tasks::{RunLog, RunRecord};
use std::collections::VecDeque;

fn spec_by_key(key: &str) -> &'static super::rules::RuleSpec {
    specs()
        .unwrap()
        .iter()
        .find(|spec| spec.key == key)
        .unwrap_or_else(|| panic!("规则表应包含 {key}"))
}

#[test]
fn only_file_tools_expose_rule_sections() {
    for tool in jchtools_foundation::tool_catalog::tools() {
        assert_eq!(
            tool.key.sections().is_empty(),
            !matches!(tool.key, Tool::Extract | Tool::Organizer),
            "{} 的规则分区不正确",
            tool.name
        );
    }
}

#[test]
fn convert_counts_progress_and_note() {
    let mut counts = ConvertCounts::default();
    assert!((counts.progress() - (-1.0)).abs() < f32::EPSILON);
    assert_eq!(counts.note(), "正在扫描");
    counts.total = Some(0);
    assert!((counts.progress() - 1.0).abs() < f32::EPSILON);
    counts.total = Some(4);
    counts.completed = 1;
    assert!((counts.progress() - 0.25).abs() < f32::EPSILON);
    assert_eq!(counts.note(), "1 / 4");
    counts.completed = 9;
    assert!(
        (counts.progress() - 1.0).abs() < f32::EPSILON,
        "进度必须钳在 1"
    );
}

// 覆盖 C-11/H-02：就绪只由「后台快照 + 当前界面配置/目录」决定。
#[test]
fn plan_readiness_fails_closed_on_stale_snapshot() {
    let config = Config::default();
    let directory = "D:/data";
    let snapshot = |status: Option<&str>, requested: &str, root_matches: bool, db: &Config| {
        let mut config_json = serde_json::to_value(db).unwrap();
        config_json.as_object_mut().unwrap().remove("theme");
        PlanSnapshot {
            status: status.map(str::to_string),
            config_json: Some(config_json),
            root_matches,
            requested_directory: requested.to_string(),
            summary: None,
        }
    };
    assert!(matches!(
        classify_plan_snapshot(
            Some(&snapshot(Some("ready"), directory, true, &config)),
            directory,
            &config
        ),
        PlanReadyState::Ready
    ));
    assert!(matches!(
        classify_plan_snapshot(
            Some(&snapshot(Some("ready"), "D:/other", true, &config)),
            directory,
            &config
        ),
        PlanReadyState::Changed
    ));
    let other = Config {
        clean_temp: true,
        ..Config::default()
    };
    assert!(matches!(
        classify_plan_snapshot(
            Some(&snapshot(Some("ready"), directory, true, &other)),
            directory,
            &config
        ),
        PlanReadyState::Changed
    ));
    assert!(matches!(
        classify_plan_snapshot(
            Some(&snapshot(Some("ready"), directory, false, &config)),
            directory,
            &config
        ),
        PlanReadyState::Changed
    ));
    assert!(matches!(
        classify_plan_snapshot(
            Some(&snapshot(Some("finished"), directory, true, &config)),
            directory,
            &config
        ),
        PlanReadyState::Finished
    ));
    assert!(matches!(
        classify_plan_snapshot(
            Some(&snapshot(None, directory, true, &config)),
            directory,
            &config
        ),
        PlanReadyState::Unavailable
    ));
    assert!(matches!(
        classify_plan_snapshot(None, directory, &config),
        PlanReadyState::Unavailable
    ));
    assert!(PlanReadyState::Ready.editable());
    assert!(PlanReadyState::Changed.editable());
    assert!(!PlanReadyState::Finished.editable());
    assert!(!PlanReadyState::Unavailable.editable());
    assert!(PlanReadyState::Ready.status_text().contains("可以确认执行"));
    assert!(PlanReadyState::Unavailable
        .status_text()
        .contains("无法读取任务库"));
}

// 覆盖 R-03/R-04：解压专属防护参数不改变整理计划，改整理规则仍须失效。
#[test]
fn extract_only_config_change_keeps_organizer_plan_ready() {
    let directory = "D:/data";
    // 快照按旧格式保存整个配置（只去 theme），验证比较口径本身忽略解压专属字段。
    let mut config_json = serde_json::to_value(Config::default()).unwrap();
    config_json.as_object_mut().unwrap().remove("theme");
    let snapshot = PlanSnapshot {
        status: Some("ready".into()),
        config_json: Some(config_json),
        root_matches: true,
        requested_directory: directory.to_string(),
        summary: None,
    };

    let extract_changed = Config {
        max_depth: 3,
        max_entries: 500,
        max_ratio: 0,
        reserve_bytes: 0,
        ..Config::default()
    };
    assert!(
        matches!(
            classify_plan_snapshot(Some(&snapshot), directory, &extract_changed),
            PlanReadyState::Ready
        ),
        "解压专属参数不应使整理计划失效"
    );

    for organizer_changed in [
        Config {
            dedup_same_name: false,
            ..Config::default()
        },
        Config {
            keep_duplicate: KeepPolicy::Oldest,
            ..Config::default()
        },
        Config {
            global_delete: DeleteMode::Keep,
            ..Config::default()
        },
        Config {
            hash_workers: 1,
            ..Config::default()
        },
        Config {
            recursive: false,
            ..Config::default()
        },
        Config {
            exclusions: "*.tmp".into(),
            ..Config::default()
        },
    ] {
        assert!(
            matches!(
                classify_plan_snapshot(Some(&snapshot), directory, &organizer_changed),
                PlanReadyState::Changed
            ),
            "整理规则变化必须使整理计划失效：{organizer_changed:?}"
        );
    }
}

// 覆盖 U-03, C-11（进度分母只含仍勾选且待执行的项）
#[test]
fn count_selected_pending_ignores_unselected_and_done() {
    use jchtools_file_core::config::DeleteMode;
    use jchtools_file_core::model::{Action, ActionKind};
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path()).unwrap();
    for (selected, state) in [
        (true, "pending"),
        (true, "pending"),
        (false, "pending"),
        (true, "done"),
    ] {
        let action = Action {
            id: 0,
            kind: ActionKind::Delete,
            source: format!("a-{selected}-{state}"),
            target: None,
            reason: String::new(),
            expected: None,
            keeper: None,
            hash: None,
            mode: DeleteMode::Keep,
            selected,
            state: state.to_string(),
        };
        let id = db.add_action(&action).unwrap();
        if state != "pending" {
            db.mark_action(id, state).unwrap();
        }
    }
    drop(db);
    assert_eq!(count_selected_pending(dir.path()).unwrap(), 2);
}

// 覆盖 C-11（计划行终态必须中文显示，且终态不得落入可勾选状态）
#[test]
fn plan_row_state_maps_terminal_states_to_chinese() {
    assert_eq!(plan_row_state(true, "done"), "已执行");
    assert_eq!(plan_row_state(true, "skipped"), "已跳过");
    assert_eq!(plan_row_state(true, "failed"), "执行失败");
    assert_eq!(plan_row_state(true, "已执行"), "已执行");
    assert_eq!(plan_row_state(true, "已跳过"), "已跳过");
    assert_eq!(plan_row_state(true, "执行失败"), "执行失败");
    assert_eq!(plan_row_state(true, "pending"), "待执行");
    assert_eq!(plan_row_state(false, "pending"), "已取消勾选");
    assert_eq!(plan_row_state(true, "unselected"), "待执行");
    assert_eq!(plan_row_state(false, "unselected"), "已取消勾选");
    assert_eq!(plan_row_state(true, "待执行"), "待执行");
    assert_eq!(plan_row_state(false, "已取消勾选"), "已取消勾选");
    assert_eq!(plan_row_state(true, "custom-state"), "custom-state");
    for terminal in ["done", "skipped", "failed", "已执行", "已跳过", "执行失败"] {
        assert!(
            !matches!(plan_row_state(true, terminal), "待执行" | "已取消勾选"),
            "终态 {terminal} 不得映射为可勾选状态"
        );
    }
}

// 覆盖 C-11（页面结果只按当前页面代际与视图筛选应用）
#[test]
fn plan_page_event_rejects_stale_generation_and_filter() {
    assert!(!plan_page_event_accepted(5, 6, None, None));
    assert!(plan_page_event_accepted(
        6,
        6,
        Some("delete"),
        Some("delete")
    ));
    assert!(plan_page_event_accepted(6, 6, None, None));
    assert!(!plan_page_event_accepted(6, 6, None, Some("delete")));
    assert!(!plan_page_event_accepted(7, 6, None, None));
}

// 附录 D：只有当前工具实际启用的数字字段参与门禁。
#[test]
fn invalid_number_error_gates_only_enabled_fields() {
    let mut state = super::run::initial_state();
    assert_eq!(invalid_number_error(&state, Tool::Extract), None);
    state
        .invalid_rule_inputs
        .insert("max_depth".into(), "x".into());
    let error = invalid_number_error(&state, Tool::Extract).expect("解压工具应被门禁");
    assert!(error.contains("最大嵌套层数"), "{error}");
    assert_eq!(invalid_number_error(&state, Tool::Organizer), None);
    assert_eq!(invalid_number_error(&state, Tool::Md), None);
    // 容量阈值仅在大文件开关开启时参与门禁（整数口径文案换成容量单位提示）。
    state
        .invalid_rule_inputs
        .insert("large_threshold_bytes".into(), "x".into());
    assert_eq!(invalid_number_error(&state, Tool::Organizer), None);
    state.config.large_files = true;
    let error = invalid_number_error(&state, Tool::Organizer).expect("大文件阈值应被门禁");
    assert!(error.contains("大文件阈值"), "{error}");
    assert!(error.contains("KiB"), "{error}");
}

// 覆盖 X-04, X-05, R-02, C-08：规则表只暴露合同允许的开关与工具归属。
#[test]
fn rules_table_exposes_only_contracted_switches() {
    let all = specs().unwrap();
    let keys: Vec<&str> = all.iter().map(|spec| spec.key.as_str()).collect();
    for forbidden in [
        "nested_archives",
        "archive_delete",
        "extract_conflict",
        "conflict_delete",
        "clean_empty_dirs",
        "cleanup_delete",
    ] {
        assert!(!keys.contains(&forbidden), "规则表不得再有 {forbidden} 行");
    }
    for required in [
        "clean_junk",
        "clean_temp",
        "clean_zero",
        "clean_copy_name",
        "normalize_names",
        "fix_extension",
        "junk_delete",
        "temp_delete",
        "zero_delete",
    ] {
        assert!(keys.contains(&required), "规则表必须保留 {required}");
    }
    let mut seen = std::collections::HashSet::new();
    for key in &keys {
        assert!(seen.insert(*key), "规则 key 不得重复：{key}");
    }
    assert_eq!(spec_by_key("max_depth").tools, ["extract"]);
    assert_eq!(spec_by_key("dedup_same_name").tools, ["organizer"]);
    let recursive = spec_by_key("recursive");
    assert!(recursive.tools.iter().any(|tool| tool == "extract"));
    assert!(recursive.tools.iter().any(|tool| tool == "organizer"));
}

#[test]
fn hint_for_choice_uses_third_field_else_default_hint() {
    let spec = spec_by_key("keep_duplicate");
    let newest = hint_for(spec, &serde_json::json!("newest"));
    let oldest = hint_for(spec, &serde_json::json!("oldest"));
    assert_ne!(newest, oldest);
    assert!(newest.contains("修改时间最新"), "{newest}");
    assert!(oldest.contains("修改时间最旧"), "{oldest}");
    for hint in [&newest, &oldest] {
        assert!(hint.contains("时间相同按路径稳定决胜"), "{hint}");
    }
    assert_eq!(hint_for(spec, &serde_json::json!("unknown")), spec.hint);
    assert_eq!(hint_for(spec, &serde_json::json!(3)), spec.hint);
}

#[test]
fn parse_capacity_accepts_units_and_rejects_non_integral_bytes() {
    assert_eq!(parse_capacity("42", false), Ok(42));
    assert_eq!(parse_capacity("1.5", false), Err(()));
    assert_eq!(parse_capacity("-1", false), Err(()));
    assert_eq!(parse_capacity("1024", true), Ok(1024));
    assert_eq!(parse_capacity("1 KiB", true), Ok(1024));
    assert_eq!(parse_capacity("1.5KiB", true), Ok(1536));
    assert_eq!(parse_capacity("2mib", true), Ok(2 * 1024 * 1024));
    assert_eq!(parse_capacity(" 3B ", true), Ok(3));
    assert_eq!(parse_capacity("0.1KiB", true), Err(()));
    assert_eq!(parse_capacity("1XB", true), Err(()));
    assert_eq!(parse_capacity("", true), Err(()));
    assert_eq!(parse_capacity(".", true), Err(()));
    assert_eq!(parse_capacity("99999999999999999999TiB", true), Err(()));
}

#[test]
fn rule_visibility_follows_tier_and_dependency_switches() {
    let config = Config::default();
    // 高级层默认隐藏（recursive 为基础层，max_depth 为高级层）。
    assert!(rule_visible(spec_by_key("recursive"), &config, false));
    assert!(!rule_visible(spec_by_key("max_depth"), &config, false));
    assert!(rule_visible(spec_by_key("max_depth"), &config, true));
    // 大文件阈值：开关关闭且仍是默认值时不显示，改过值或开启开关后必须可见。
    let threshold = spec_by_key("large_threshold_bytes");
    let mut changed = Config::default();
    assert!(!rule_visible(threshold, &changed, true));
    changed.large_files = true;
    assert!(rule_visible(threshold, &changed, true));
    changed.large_files = false;
    changed.large_threshold_bytes = 5;
    assert!(rule_visible(threshold, &changed, true));
    // 清理删除方式：类别关闭且仍跟随全局时不显示，改过值后可见。
    let junk_delete = spec_by_key("junk_delete");
    let mut off = Config {
        clean_junk: false,
        ..Config::default()
    };
    assert!(!rule_visible(junk_delete, &off, true));
    off.junk_delete = DeleteChoice::Keep;
    assert!(rule_visible(junk_delete, &off, true));
}

// 覆盖 M-08（小数大小换算后为正整数字节即合法）
#[test]
fn split_size_accepts_integral_fractions_and_rejects_zero() {
    assert_eq!(parse_size_bytes("0.5", 1), Ok(512 * 1024));
    assert_eq!(parse_size_bytes("0.5", 0), Ok(512));
    assert_eq!(parse_size_bytes("1.5", 0), Ok(1536));
    assert!(parse_size_bytes("0", 0).is_err());
    assert!(parse_size_bytes("0.1", 0).is_err());
    assert!(parse_size_bytes("0.0", 1).is_err());
    assert!(parse_size_bytes("", 0).is_err());
    assert!(parse_size_bytes("abc", 0).is_err());
    assert!(parse_size_bytes("-1", 0).is_err());
}

#[test]
fn split_size_accepts_exact_byte_fractions() {
    assert_eq!(parse_size_bytes(".5", 0), Ok(512));
    assert_eq!(parse_size_bytes("0.0009765625", 0), Ok(1));
    assert_eq!(parse_size_bytes("0.00000095367431640625", 1), Ok(1));
    assert_eq!(
        parse_size_bytes("1.000000000000000000000", 1),
        Ok(1024 * 1024)
    );
    assert!(parse_size_bytes("0.00000095367431640624", 1).is_err());
    assert!(parse_size_bytes("0.000", 0).is_err());
}

#[test]
fn normalize_output_name_appends_md_and_rejects_separators() {
    assert_eq!(normalize_output_name("  merged ").unwrap(), "merged.md");
    assert_eq!(normalize_output_name("merged.md").unwrap(), "merged.md");
    assert_eq!(normalize_output_name("merged.MD").unwrap(), "merged.MD");
    assert!(normalize_output_name("").is_err());
    assert!(normalize_output_name("   ").is_err());
    assert!(normalize_output_name("a/b").is_err());
    assert!(normalize_output_name("a\\b").is_err());
    assert!(normalize_output_name("C:evil").is_err());
}

#[test]
fn directory_dialog_start_only_for_existing_dirs() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        super::task_flow::directory_dialog_start(dir.path().to_str().unwrap()),
        Some(dir.path().to_path_buf())
    );
    let file = dir.path().join("f.txt");
    std::fs::write(&file, b"x").unwrap();
    assert_eq!(
        super::task_flow::directory_dialog_start(file.to_str().unwrap()),
        None
    );
    assert_eq!(
        super::task_flow::directory_dialog_start(dir.path().join("missing").to_str().unwrap()),
        None
    );
    assert_eq!(super::task_flow::directory_dialog_start(""), None);
}

// 覆盖 X-02, S-02, X-05：确认文案完整披露删除后果，且不出现覆盖/冲突策略授权。
#[test]
fn extract_confirm_text_discloses_deletion_rules() {
    let text = extract_confirm_text(
        "清点到 2 个压缩包（按当前扫描范围，已排除「解压失败」目录）。\n",
        "D:/data",
    );
    assert!(text.contains("永久删除"), "{text}");
    assert!(text.contains("不可恢复"), "{text}");
    assert!(text.contains("保留"), "{text}");
    assert!(text.contains("已有文件"), "{text}");
    assert!(text.contains("自动改文件名"), "{text}");
    assert!(text.contains("「解压失败」"), "{text}");
    assert!(text.contains("目标目录：D:/data"), "{text}");
    assert!(
        !text.contains("覆盖") && !text.contains("冲突策略"),
        "{text}"
    );
}

fn make_fail_db(dir: &std::path::Path) {
    let db = Database::create(dir).unwrap();
    db.log("解压", "bad.7z", "", "失败", "压缩包已损坏", 0)
        .unwrap();
    db.log(
        "解压",
        "bad.7z",
        "解压失败/bad.7z",
        "移入解压失败",
        "解压失败：压缩包已损坏",
        0,
    )
    .unwrap();
    db.log(
        "解压",
        "bad.7z.002",
        "解压失败/bad.7z.002",
        "移入解压失败",
        "解压失败：压缩包已损坏",
        0,
    )
    .unwrap();
    db.log(
        "解压",
        "part.zip",
        "",
        "未完全解开",
        "有成员被跳过或未落盘（排除规则）；原包保留",
        0,
    )
    .unwrap();
    db.log(
        "解压",
        "part.zip",
        "解压失败/part.zip",
        "移入解压失败",
        "未能完全解开：有成员被跳过",
        0,
    )
    .unwrap();
    db.log(
        "解压",
        "ok.zip",
        "",
        "成功",
        "已完全解开；原包与分卷按 X-05 永久删除",
        0,
    )
    .unwrap();
    db.log(
        "删除",
        "ok2.zip",
        "",
        "失败",
        "源包清理未完成：删除时出错",
        0,
    )
    .unwrap();
    db.log("任务", "", "", "完成", "解压结束：成功 1 包", 0)
        .unwrap();
}

// 覆盖 U-10, X-06（失败列表直查：每失败包/卷集一项，成功与任务级记录不出现，
// 源包清理失败单独标明阶段，无隔离记录如实留空）。
#[test]
fn fail_page_groups_failed_events_per_volume_set() {
    let dir = tempfile::tempdir().unwrap();
    make_fail_db(dir.path());
    let page = query_fail_page(dir.path(), 0, 0, 5).unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.generation, 5);
    assert!(!page.has_more);
    assert_eq!(page.items.len(), 3);
    assert_eq!(page.items[0].stage, "解压失败");
    assert_eq!(page.items[0].source, "bad.7z");
    assert_eq!(page.items[0].reason, "压缩包已损坏");
    assert!(
        page.items[0].target.starts_with("解压失败/bad.7z")
            && page.items[0].target.contains("2 个卷"),
        "{}",
        page.items[0].target
    );
    assert_eq!(page.items[1].stage, "未完全解开");
    assert_eq!(page.items[1].source, "part.zip");
    assert_eq!(page.items[1].target, "解压失败/part.zip");
    assert_eq!(page.items[2].stage, "源包清理失败（X-05）");
    assert_eq!(page.items[2].source, "ok2.zip");
    assert_eq!(page.items[2].target, "");
}

// 覆盖 U-10 / X-06：部分隔离不得宣称整组成功，隔离失败原因并入原失败项。
#[test]
fn fail_page_retains_partial_quarantine_error_and_all_moved_locations() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path()).unwrap();
    db.log("解压", "bad.7z.001", "", "失败", "压缩包损坏", 0)
        .unwrap();
    for suffix in ["001", "002"] {
        db.log(
            "解压",
            &format!("bad.7z.{suffix}"),
            &format!("解压失败/bad (1).7z.{suffix}"),
            "移入解压失败",
            "压缩包损坏",
            0,
        )
        .unwrap();
    }
    let isolation_error = "未移动的源项 bad.7z.003 仍在原位置：拒绝访问";
    db.log("解压", "bad.7z.001", "", "隔离失败", isolation_error, 0)
        .unwrap();
    db.log("解压", "next.zip", "", "失败", "下一包错误", 0)
        .unwrap();
    drop(db);
    let page = query_fail_page(dir.path(), 0, 0, 1).unwrap();
    assert_eq!(page.total, 2, "隔离失败是原失败包的详情，不另计一包");
    let first = &page.items[0];
    assert!(first.reason.contains("压缩包损坏"));
    assert!(first.reason.contains(isolation_error), "{}", first.reason);
    assert!(first.target.contains("解压失败/bad (1).7z.001"));
    assert!(first.target.contains("解压失败/bad (1).7z.002"));
    assert!(!first.target.contains("整组"), "部分移动不能宣称整组已隔离");
    assert_eq!(page.items[1].reason, "下一包错误");
    assert!(page.items[1].target.is_empty());
}

#[test]
fn fail_page_paginates_beyond_single_page_limit() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::create(dir.path()).unwrap();
        for i in 0..305 {
            db.log(
                "解压",
                &format!("bad{i}.zip"),
                "",
                "失败",
                &format!("损坏 {i}"),
                0,
            )
            .unwrap();
        }
    }
    let first = query_fail_page(dir.path(), 0, 0, 1).unwrap();
    assert_eq!((first.total, first.items.len()), (305, 100));
    assert!(first.has_more);
    let second = query_fail_page(dir.path(), first.last_id, 1, 1).unwrap();
    assert_eq!(second.items.len(), 100);
    assert!(second.has_more);
    let third = query_fail_page(dir.path(), second.last_id, 2, 1).unwrap();
    let fourth = query_fail_page(dir.path(), third.last_id, 3, 1).unwrap();
    assert_eq!(fourth.items.len(), 5);
    assert!(!fourth.has_more);
    assert_eq!(fourth.items[4].source, "bad304.zip");
}

#[test]
fn fail_page_on_missing_directory_is_error_not_empty_page() {
    let dir = tempfile::tempdir().unwrap();
    assert!(query_fail_page(&dir.path().join("missing"), 0, 0, 1).is_err());
}

// 覆盖 S-07, U-10：日志环形缓冲 300 条上限与面板文本顺序。
#[test]
fn event_log_respects_300_cap_and_panel_text_reverses() {
    let mut logs = VecDeque::new();
    for i in 0..300 {
        push_event_log(&mut logs, format!("日志 {i}"));
    }
    push_event_log(&mut logs, "任务失败：测试".into());
    assert_eq!(logs.len(), 300);
    assert_eq!(logs.back().map(String::as_str), Some("任务失败：测试"));
    assert_eq!(logs.front().map(String::as_str), Some("日志 1"));
    let text = log_panel_text(&logs);
    assert!(text.starts_with("任务失败：测试\n日志 299"), "{text:.40}");
    assert_eq!(log_panel_text(&VecDeque::new()), "");
    let small: VecDeque<String> = ["a".into(), "b".into()].into_iter().collect();
    assert_eq!(log_panel_text(&small), "b\na");
}

// 覆盖 R-03/S-04：缩小范围纯逻辑（界面刷新在窗口层，不在此测试）。
#[test]
fn scope_notice_only_when_scope_narrowed() {
    assert_eq!(super::ui_state::scope_notice(&Config::default()), None);
    let no_recursive = Config {
        recursive: false,
        ..Config::default()
    };
    let notice = super::ui_state::scope_notice(&no_recursive).unwrap();
    assert!(notice.starts_with("已缩小处理范围"), "{notice}");
    assert!(notice.contains("子目录"), "{notice}");
    assert!(notice.contains("Git 目录仍始终整树排除"), "{notice}");
    let no_hidden = Config {
        include_hidden: false,
        ..Config::default()
    };
    assert!(super::ui_state::scope_notice(&no_hidden)
        .unwrap()
        .contains("隐藏属性"));
    let exclusions = Config {
        exclusions: "  temp/  ".into(),
        ..Config::default()
    };
    assert!(super::ui_state::scope_notice(&exclusions)
        .unwrap()
        .contains("排除路径规则"));
    let blank_exclusions = Config {
        exclusions: "   ".into(),
        ..Config::default()
    };
    assert_eq!(super::ui_state::scope_notice(&blank_exclusions), None);
}

#[test]
fn entry_from_args_parses_flags_without_window() {
    let parse = |args: &[&str]| Entry::from_args(args.iter().map(|a| std::ffi::OsString::from(*a)));
    assert_eq!(parse(&[]), Entry::Extract);
    assert_eq!(parse(&["--bogus"]), Entry::Extract);
    assert_eq!(parse(&["--snap-ocr-settings"]), Entry::Snap);
    assert_eq!(parse(&["--settings"]), Entry::Settings);
    assert_eq!(
        parse(&["--settings", "--snap-ocr-settings"]),
        Entry::Settings
    );
    assert_eq!(
        parse(&["--snap-ocr-settings", "--settings"]),
        Entry::Settings
    );
    assert_eq!(parse(&["--update-about"]), Entry::About);
    assert_eq!(parse(&["--update-about", "0.4.0"]), Entry::Extract);
}

#[cfg(windows)]
#[test]
fn activation_message_maps_entries() {
    let msg = |args: &[&str]| {
        super::run::activation_message(args.iter().map(|a| std::ffi::OsString::from(*a)))
    };
    assert_eq!(msg(&[]).as_deref(), Some("open"));
    assert_eq!(msg(&["--settings"]).as_deref(), Some("settings"));
    assert_eq!(msg(&["--snap-ocr-settings"]).as_deref(), Some("snap"));
    assert_eq!(
        msg(&["--update-activation", "https://example.invalid/x"]).as_deref(),
        Some("update:https://example.invalid/x")
    );
    assert_eq!(msg(&["--update-activation", "x", "extra"]), None);
    assert_eq!(msg(&["--update-activation"]), None);
}

#[test]
fn snap_probe_pipe_only_missing_ping_connect() {
    assert!(missing_snap_probe_pipe("ping", "connect", Some(2)));
    for code in [Some(5), Some(231), None] {
        assert!(!missing_snap_probe_pipe("ping", "connect", code));
    }
    assert!(!missing_snap_probe_pipe("ping", "receive_timeout", Some(2)));
    assert!(!missing_snap_probe_pipe("get-state", "connect", Some(2)));
    assert!(!missing_snap_probe_pipe("capture", "connect", Some(2)));
}

// 覆盖 E-4：Shift 符号映射表逐对审计（与 worker 侧表一致）。
#[test]
fn snap_shift_symbol_map_covers_every_pair() {
    let shifted = "!@#$%^&*()~_+{}|:\"<>?";
    let keys = "1234567890`-=[]\\;',./";
    for (symbol, base) in shifted.chars().zip(keys.chars()) {
        assert_eq!(
            normalize_recorded_primary_key(&symbol.to_string(), true),
            Some(base),
            "Shift+{symbol} 必须映射回基础键 {base}"
        );
        assert_eq!(
            normalize_recorded_primary_key(&base.to_string(), true),
            Some(base),
            "基础键 {base} 不得被改写"
        );
    }
    for symbol in ['&', '~', '/', '\''] {
        assert_eq!(
            normalize_recorded_primary_key(&symbol.to_string(), false),
            Some(symbol)
        );
    }
    assert_eq!(normalize_recorded_primary_key("A", true), Some('A'));
    assert_eq!(normalize_recorded_primary_key("ab", true), None);
    assert_eq!(normalize_recorded_primary_key("", true), None);
}

#[test]
fn copy_kb_parsing_and_formatting_are_exact_inverses() {
    assert_eq!(parse_copy_kb("1").unwrap(), 1000);
    assert_eq!(parse_copy_kb(" 1.5 ").unwrap(), 1500);
    assert_eq!(parse_copy_kb("0.001").unwrap(), 1);
    assert_eq!(
        parse_copy_kb("0.000").unwrap_err(),
        "最大图片大小必须大于 0"
    );
    assert!(parse_copy_kb("").is_err());
    assert!(parse_copy_kb("-1").is_err());
    assert!(parse_copy_kb("0").is_err());
    assert!(parse_copy_kb("1e3").is_err());
    assert!(parse_copy_kb("1.0001").is_err());
    assert!(parse_copy_kb("999999999999999999999").is_err());
    assert_eq!(format_copy_kb(0), "0");
    assert_eq!(format_copy_kb(1000), "1");
    assert_eq!(format_copy_kb(1500), "1.5");
    assert_eq!(format_copy_kb(1), "0.001");
    assert_eq!(format_copy_kb(1001), "1.001");
    for bytes in [1_usize, 999, 1000, 1500, 123_456] {
        assert_eq!(parse_copy_kb(&format_copy_kb(bytes)).unwrap(), bytes);
    }
}

#[test]
fn snap_attach_main_exe_rejects_before_any_pipe_request() {
    let err =
        snap_attach_main_exe(serde_json::json!({"ok": false, "error": "服务拒绝"})).unwrap_err();
    assert_eq!(err, "服务拒绝");
    let err = snap_attach_main_exe(serde_json::json!({"ok": false})).unwrap_err();
    assert!(err.contains("截图服务心跳失败"), "{err}");
    let err = snap_attach_main_exe(serde_json::json!({
        "ok": true, "shared_xberg_protocol": 2, "background_service_protocol": 1
    }))
    .unwrap_err();
    assert_eq!(
        err,
        "当前后台协议不兼容，请退出旧版或完成安装维护；未启动第二个引擎"
    );
}

#[test]
fn format_last_check_falls_back_and_formats_rfc3339() {
    assert_eq!(format_last_check(None), "尚未检查");
    assert_eq!(format_last_check(Some("not-a-date")), "not-a-date");
    let formatted = format_last_check(Some("2026-01-02T03:04:05+00:00"));
    assert_eq!(formatted.len(), 19, "{formatted}");
    assert_eq!(&formatted[4..5], "-");
    assert_eq!(&formatted[7..8], "-");
    assert_eq!(&formatted[10..11], " ");
    assert!(!formatted.contains('T'));
}

#[test]
fn validate_timeout_secs_requires_positive_representable_value() {
    assert_eq!(parse_validate_timeout_secs("60").unwrap(), 60);
    assert!(parse_validate_timeout_secs("0")
        .unwrap_err()
        .contains("大于 0"));
    assert!(parse_validate_timeout_secs("abc").is_err());
    assert!(parse_validate_timeout_secs("").is_err());
    assert!(parse_validate_timeout_secs("-1").is_err());
    assert!(parse_validate_timeout_secs(&u64::MAX.to_string())
        .unwrap_err()
        .contains("超出系统可表示范围"));
}

#[test]
fn scheduled_timestamp_and_positive_parsing() {
    assert_eq!(timestamp(0), "1970-01-01 00:00:00 UTC");
    assert_eq!(timestamp(-1), "1969-12-31 23:59:59 UTC");
    assert_eq!(timestamp(i64::MAX), format!("{} ms UTC", i64::MAX));
    assert_eq!(positive(" 42 ", "间隔").unwrap(), 42);
    assert!(positive("", "间隔")
        .unwrap_err()
        .contains("间隔必须是正整数"));
    assert!(positive("12a", "间隔").is_err());
    assert!(positive("-3", "间隔").is_err());
    assert!(positive("0", "间隔")
        .unwrap_err()
        .contains("间隔必须是范围内的正整数"));
}

#[test]
fn scheduled_log_text_renders_record_and_streams() {
    let log = RunLog {
        record: RunRecord {
            id: 1,
            task_id: 2,
            started_at: 0,
            ended_at: None,
            duration_ms: None,
            trigger: "手动".into(),
            status: "运行中".into(),
            exit_code: None,
            command: "echo hi".into(),
            working_directory: "C:/work".into(),
            truncated: false,
            launch_failure: None,
        },
        stdout: "out".into(),
        stderr: "err".into(),
    };
    let text = log_text(&log);
    assert!(text.contains("命令：echo hi"), "{text}");
    assert!(text.contains("尚未结束"), "{text}");
    assert!(text.contains("不可用"), "{text}");
    assert!(text.contains("--- 错误输出 stderr ---"), "{text}");
    assert!(text.contains("\nout"), "{text}");
    assert!(text.ends_with("err"), "{text}");
}

// 主题读取：缺文件不建库；已有键按原值返回；无行返回 None（临时库）。
#[test]
fn theme_load_reads_existing_preference_without_creating_db() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(theme::load(root.path()).unwrap(), None);
    assert!(!root.path().join("config.sqlite3").exists());
    let db = rusqlite::Connection::open(root.path().join("config.sqlite3")).unwrap();
    db.execute_batch("CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    assert_eq!(theme::load(root.path()).unwrap(), None);
    db.execute(
        "INSERT INTO app_settings(key,value) VALUES('theme','dark')",
        rusqlite::params![],
    )
    .unwrap();
    drop(db);
    assert_eq!(theme::load(root.path()).unwrap().as_deref(), Some("dark"));
}
