//! 文件系统边界回归（S-01 / S-04）：
//! - F01：所选根或其祖先含 junction / 其他 reparse point 时两工具拒绝开始（S-04 主句，
//!   修复前 normalize_root 先 canonicalize，reparse 身份丢失、链接目标树被处理）。
//! - F02：`.jchtools-link-*` 名称和旧修改时间不证明工具所有权；既有用户硬链接
//!   在范围外保持原位，在范围内按普通文件归类并保留，不作为独立副本删除。
//!
//! 全部数据在 tempfile 内生成。
#![allow(clippy::many_single_char_names)]

use super::test_support::{set_mtime, Fixture};
use super::*;
use jchtools_file_core::control::{Context, Control};
use std::{fs, path::Path, sync::Arc, time::Duration};

/// 状态目录下已创建的任务库数量（0 = 未创建任何计划）。
fn count_task_dirs(state: &Path) -> usize {
    let entries = match fs::read_dir(jchtools_file_core::task::task_directories(state).unwrap()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(error) => panic!("读取任务目录失败，不能据此认定未创建计划：{error}"),
    };
    entries
        .map(|entry| entry.expect("读取任务目录项失败"))
        .count()
}

/// 创建带旧内部前缀、修改时间为 25 小时前的既有用户硬链接（链接数 ≥ 2）。
/// 夹具没有注册工具残留或记录本次所有权，名称和时龄都不授予清理权限。
fn make_stale_link_temp(dir: &Path, keeper: &Path, tag: &str) -> PathBuf {
    let path = dir.join(format!(".jchtools-link-{tag}"));
    fs::hard_link(keeper, &path).unwrap();
    set_mtime(&path, std::time::SystemTime::now() - Duration::from_hours(25));
    path
}


// ---------------------------------------------------------------------------
// F02 · S-01 / C-04：既有用户硬链接的范围保护与正常归类
// ---------------------------------------------------------------------------

// 覆盖 S-01（回归：glob 排除子树内的 .jchtools-link-* 硬链接不得在执行前被清理；
// 修复前 apply 的独立全盘 WalkDir 不应用本次范围设置，静默删除）
#[test]
fn f02_keeps_link_temps_inside_glob_excluded_subtree() {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("excl")).unwrap();
    let keeper = f.root.join("keeper.txt");
    fs::write(&keeper, "唯一内容").unwrap();
    let residue = make_stale_link_temp(&f.root.join("excl"), &keeper, "glob");

    let cfg = Config {
        exclusions: "excl".into(),
        ..Config::default()
    };
    let task = prepare_at(&f.root, cfg, Context::default(), &f.state).unwrap();
    apply(&task.directory, Context::default()).unwrap();

    assert!(
        residue.exists(),
        "排除子树内的 .jchtools-link-* 不在本次范围内，不得删除（S-01）"
    );
    assert_eq!(fs::read_to_string(&residue).unwrap(), "唯一内容");
}

// 覆盖 S-01（回归：关闭递归后深层目录不在扫描范围内，其中的残留不得清理）
#[test]
fn f02_keeps_link_temps_below_nonrecursive_scope() {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("sub")).unwrap();
    let keeper = f.root.join("keeper.txt");
    fs::write(&keeper, "唯一内容").unwrap();
    let residue = make_stale_link_temp(&f.root.join("sub"), &keeper, "deep");

    let cfg = Config {
        recursive: false,
        ..Config::default()
    };
    let task = prepare_at(&f.root, cfg, Context::default(), &f.state).unwrap();
    apply(&task.directory, Context::default()).unwrap();

    assert!(residue.exists(), "非递归范围之外的深层残留不得删除（S-01）");
}

// 覆盖 C-07/C-10/S-02：确认后若已请求停止，不执行计划也不做最终空目录清理。
#[test]
fn f02_keeps_link_temps_when_stop_requested_before_apply() {
    let f = Fixture::new();
    let keeper = f.root.join("keeper.txt");
    fs::write(&keeper, "唯一内容").unwrap();
    let residue = make_stale_link_temp(&f.root, &keeper, "cancel");
    let junk = f.write_now("Thumbs.db", b"planned deletion");
    let empty = f.root.join("empty");
    fs::create_dir(&empty).unwrap();

    let task = prepare_at(&f.root, Config::default(), Context::default(), &f.state).unwrap();
    assert_eq!(task.summary.planned_delete, 1);
    let control = Control::default();
    control.cancel();
    let cancelled = Context {
        control: Arc::new(control),
        events: None,
    };
    let error = apply(&task.directory, cancelled).unwrap_err();
    assert!(error.to_string().contains("任务已取消"), "{error:#}");
    let db = Database::open_existing(&task.directory).unwrap();
    assert_eq!(db.get::<String>("status").unwrap(), "cancelled");
    let summary = db.summary().unwrap();
    assert_eq!(summary.errors, task.summary.errors);
    assert_eq!(summary.deleted, 0);
    assert_eq!(fs::read(&junk).unwrap(), b"planned deletion");
    assert_eq!(fs::read(&keeper).unwrap(), "唯一内容".as_bytes());
    assert_eq!(fs::read(&residue).unwrap(), "唯一内容".as_bytes());
    assert!(empty.is_dir(), "取消后也不得清理实际为空的目录");
}

// 覆盖 C-01 / C-04 / C-05 / S-01；保留历史用例名，但夹具没有注册工具残留。
// 名称、时龄及另有硬链接均不是删除授权，范围内两个用户目录项应正常归类并保留。
#[test]
fn f02_removes_registered_stale_residue_within_scope() {
    let f = Fixture::new();
    let keeper = f.root.join("keeper.txt");
    let original = "唯一内容".as_bytes();
    fs::write(&keeper, original).unwrap();
    let residue = make_stale_link_temp(&f.root, &keeper, "true");

    let task = prepare_at(&f.root, Config::default(), Context::default(), &f.state).unwrap();
    assert_eq!(task.summary.scanned, 2, "两个用户目录项都必须纳入扫描");
    assert_eq!(
        task.summary.planned_delete, 0,
        "既有硬链接不得按独立副本删除"
    );
    assert_eq!(fs::read(&keeper).unwrap(), original, "分析必须只读");
    assert_eq!(
        fs::read(&residue).unwrap(),
        original,
        "分析不得清扫旧前缀目录项"
    );
    apply(&task.directory, Context::default()).unwrap();

    assert_eq!(fs::read(f.root.join("文档/keeper.txt")).unwrap(), original);
    assert_eq!(
        fs::read(f.root.join("其他").join(residue.file_name().unwrap())).unwrap(),
        original,
        "无已确认工具所有权的旧前缀硬链接应归类并完整保留"
    );
}

// 覆盖 C-01 / C-04 / C-05 / S-01；保留历史用例名，不要求无需求依据的清扫日志。
// 未注册的旧前缀夹具是用户资料；确认前原位完好，执行后两个目录项均正常归类。
#[test]
fn f02_analysis_logs_residue_notice_before_confirmation() {
    let f = Fixture::new();
    let keeper = f.root.join("keeper.txt");
    let original = "唯一内容".as_bytes();
    fs::write(&keeper, original).unwrap();
    let residue = make_stale_link_temp(&f.root, &keeper, "notice");

    let task = prepare_at(&f.root, Config::default(), Context::default(), &f.state).unwrap();
    assert_eq!(task.summary.scanned, 2, "不得凭旧内部前缀排除用户目录项");
    assert_eq!(
        task.summary.planned_delete, 0,
        "既有硬链接不得按独立副本删除"
    );
    assert_eq!(fs::read(&keeper).unwrap(), original, "确认前分析必须只读");
    assert_eq!(
        fs::read(&residue).unwrap(),
        original,
        "确认前不得清扫旧前缀目录项"
    );

    apply(&task.directory, Context::default()).unwrap();
    assert_eq!(fs::read(f.root.join("文档/keeper.txt")).unwrap(), original);
    assert_eq!(
        fs::read(f.root.join("其他").join(residue.file_name().unwrap())).unwrap(),
        original,
        "执行不得把未经注册的用户硬链接当作工具残留清扫"
    );
}

// 覆盖 S-04 / C-01 / X-08：仅带真实所有权标记的工作区被排除；
// 普通用户目录不能仅因名称恰好是工具工作目录而漏扫描。
#[test]
fn ordinary_workspace_named_directory_is_processed_without_touching_marked_workspace() {
    let f = Fixture::new();
    let wrapper = f.root.join(".jchtools-work");
    fs::create_dir_all(wrapper.join("用户资料")).unwrap();
    fs::write(wrapper.join("用户资料/report.txt"), b"user bytes").unwrap();
    let owner = "11111111-1111-4111-8111-111111111111";
    let workspace = wrapper.join(owner);
    fs::create_dir_all(workspace.join("content")).unwrap();
    fs::write(workspace.join("OWNER"), owner).unwrap();
    fs::write(workspace.join("content/keep.txt"), b"foreign workspace").unwrap();

    let task = prepare_at(&f.root, Config::default(), Context::default(), &f.state).unwrap();
    assert_eq!(
        task.summary.scanned, 1,
        "用户资料必须纳入；外来工作区内容不得读取"
    );
    apply(&task.directory, Context::default()).unwrap();
    assert_eq!(
        fs::read(f.root.join("文档/report.txt")).unwrap(),
        b"user bytes"
    );
    assert_eq!(fs::read(workspace.join("OWNER")).unwrap(), owner.as_bytes());
    assert_eq!(
        fs::read(workspace.join("content/keep.txt")).unwrap(),
        b"foreign workspace"
    );
}

// 覆盖 S-04 / C-05：同名普通文件不是目录工作区，不得静默排除。
#[test]
fn ordinary_workspace_named_file_is_processed() {
    let f = Fixture::new();
    fs::write(f.root.join(".jchtools-work"), b"user file").unwrap();
    let task = prepare_at(&f.root, Config::default(), Context::default(), &f.state).unwrap();
    assert_eq!(task.summary.scanned, 1);
    apply(&task.directory, Context::default()).unwrap();
    assert_eq!(
        fs::read(f.root.join("其他/.jchtools-work")).unwrap(),
        b"user file"
    );
}

// 覆盖 X-08 / S-04 / C-01：不能直接选择真实工作区或其后代绕过扫描排除；
// 拒绝发生在创建任务库之前，不修改外来工作区。
#[test]
fn prepare_rejects_selected_marked_workspace_and_descendants() {
    let f = Fixture::new();
    let owner = "11111111-1111-4111-8111-111111111111";
    let workspace = f.root.join(".JCHTOOLS-WORK").join(owner);
    let content = workspace.join("content");
    let nested = content.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(workspace.join("OWNER"), owner).unwrap();
    fs::write(nested.join("keep.txt"), b"foreign workspace").unwrap();
    for selected in [&workspace, &content, &nested] {
        let error = prepare_at(selected, Config::default(), Context::default(), &f.state)
            .expect_err("不能直接整理工作区或其后代");
        assert!(format!("{error:#}").contains("解压工作区"), "{error:#}");
        assert_eq!(count_task_dirs(&f.state), 0, "拒绝时不得创建计划");
    }
    assert_eq!(fs::read(workspace.join("OWNER")).unwrap(), owner.as_bytes());
    assert_eq!(
        fs::read(nested.join("keep.txt")).unwrap(),
        b"foreign workspace"
    );
}
