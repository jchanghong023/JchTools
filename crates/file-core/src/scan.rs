mod emit;
mod records;
mod run;
mod scope;
mod walk;

pub use run::scan;
pub use scope::{
    ensure_git_boundary_checked, program_self_directory_hint, special_prefixes, ScopeFilter,
    ScopePrune,
};
pub use walk::io_pool;

/// 预览格式化：取前 3 项以「、」连接，超出 3 项时追加「 等」（扫描日志共用）。
fn preview3(items: &[String]) -> String {
    let shown = items.iter().take(3).cloned().collect::<Vec<_>>().join("、");
    let more = if items.len() > 3 { " 等" } else { "" };
    format!("{shown}{more}")
}

#[cfg(test)]
use crate::rules;
#[cfg(test)]
use crate::task::{Job, QUARANTINE_DIR_NAME};
#[cfg(test)]
use std::fs;

/// 扫描日志预览格式的特征测试：锁定 preview3 的「前 3 项、顿号连接、超出追加
/// 『 等』」口径（Git 整树提示使用同一格式）。
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod preview_format_tests {
    use super::preview3;

    #[test]
    fn preview3_shows_three_items_and_marks_more_with_deng() {
        assert_eq!(preview3(&[]), "");
        assert_eq!(preview3(&["a".into()]), "a");
        assert_eq!(preview3(&["a".into(), "b".into(), "c".into()]), "a、b、c");
        assert_eq!(
            preview3(&["a".into(), "b".into(), "c".into(), "d".into()]),
            "a、b、c 等"
        );
    }
}
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod s05_scope_tests {
    use super::*;
    // 覆盖 S-05（受保护子树剪枝：命中相对前缀整树排除，兄弟目录不受影响）
    #[test]
    fn scope_filter_prunes_protected_subtree_only() {
        let excluded = rules::build_exclusions("").unwrap();
        let filter = ScopeFilter {
            excluded: &excluded,
            include_hidden: true,
            include_system: true,
            quarantine: Some(QUARANTINE_DIR_NAME),
            state_prefix: None,
            exe_prefix: None,
            protected_prefix: Some("WinRoot".to_string()),
            root_under_special: false,
        };
        let temp = tempfile::tempdir().unwrap();
        let probe = temp.path().join("x.txt");
        fs::write(&probe, b"x").unwrap();
        let meta = fs::symlink_metadata(&probe).unwrap();
        assert!(
            filter.prunes("WinRoot", "WinRoot", &meta),
            "受保护子树根必须剪枝"
        );
        assert!(
            filter.prunes("WinRoot/System32/a.dll", "a.dll", &meta),
            "受保护子树后代必须剪枝"
        );
        assert!(
            !filter.prunes("WinRootBackup/a.txt", "a.txt", &meta),
            "不得按字符串前缀误伤兄弟目录"
        );
        assert!(!filter.prunes("other/a.txt", "a.txt", &meta));
    }

    fn probe_meta(temp: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
        let probe = temp.path().join(name);
        fs::write(&probe, b"x").unwrap();
        probe
    }

    // 覆盖 S-04/S-05：状态目录前缀、隔离区整树、排除 glob 与根即特殊目录四类剪枝；
    // 兄弟同前缀与相似名不得误伤。
    #[test]
    fn scope_filter_prunes_state_quarantine_exclusions_and_special_root() {
        let temp = tempfile::tempdir().unwrap();
        let probe = probe_meta(&temp, "x.txt");
        let meta = fs::symlink_metadata(&probe).unwrap();
        let excluded = rules::build_exclusions("*.log").unwrap();
        let filter = ScopeFilter {
            excluded: &excluded,
            include_hidden: true,
            include_system: true,
            quarantine: Some(QUARANTINE_DIR_NAME),
            state_prefix: Some("state/tasks".to_string()),
            exe_prefix: Some("bin".to_string()),
            protected_prefix: None,
            root_under_special: false,
        };
        assert!(filter.prunes("state/tasks", "tasks", &meta));
        assert!(filter.prunes("state/tasks/a.db", "a.db", &meta));
        assert!(!filter.prunes("state/tasks2/a.db", "a.db", &meta));
        assert!(filter.prunes("bin/app.exe", "app.exe", &meta));
        fs::create_dir(temp.path().join(QUARANTINE_DIR_NAME)).unwrap();
        let directory = fs::symlink_metadata(temp.path().join(QUARANTINE_DIR_NAME)).unwrap();
        assert!(filter.prunes("sub/解压失败", QUARANTINE_DIR_NAME, &directory));
        assert!(filter.prunes("解压失败", QUARANTINE_DIR_NAME, &directory));
        assert!(!filter.prunes("sub/解压失败", QUARANTINE_DIR_NAME, &meta));
        assert!(!filter.prunes("解压失败x/bad.zip", "bad.zip", &meta));
        assert!(filter.prunes("a.log", "a.log", &meta));
        assert!(filter.prunes("sub/b.log", "b.log", &meta));
        assert!(!filter.prunes("a.txt", "a.txt", &meta));
        let special_root = ScopeFilter {
            excluded: &excluded,
            include_hidden: true,
            include_system: true,
            quarantine: None,
            state_prefix: None,
            exe_prefix: None,
            protected_prefix: None,
            root_under_special: true,
        };
        assert!(special_root.prunes("anything/at.all", "at.all", &meta));
    }

    #[cfg(windows)]
    fn set_file_attributes(path: &std::path::Path, attributes: u32) {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: wide 是 NUL 结尾的 UTF-16 缓冲区，调用期间不修改、不被保留。
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(
                wide.as_ptr(),
                attributes,
            )
        };
        assert_ne!(ok, 0, "设置测试文件属性失败");
    }

    #[cfg(windows)]
    #[test]
    fn scope_filter_prunes_hidden_and_system_attributes_when_excluded() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
        };
        let temp = tempfile::tempdir().unwrap();
        let probe = probe_meta(&temp, "x.txt");
        let excluded = rules::build_exclusions("").unwrap();
        let base = |include_hidden: bool, include_system: bool| ScopeFilter {
            excluded: &excluded,
            include_hidden,
            include_system,
            quarantine: None,
            state_prefix: None,
            exe_prefix: None,
            protected_prefix: None,
            root_under_special: false,
        };
        set_file_attributes(&probe, FILE_ATTRIBUTE_HIDDEN);
        let meta = fs::symlink_metadata(&probe).unwrap();
        assert!(base(false, true).prunes("x.txt", "x.txt", &meta));
        assert!(!base(true, true).prunes("x.txt", "x.txt", &meta));
        set_file_attributes(&probe, FILE_ATTRIBUTE_SYSTEM);
        let meta = fs::symlink_metadata(&probe).unwrap();
        assert!(base(true, false).prunes("x.txt", "x.txt", &meta));
        assert!(!base(true, true).prunes("x.txt", "x.txt", &meta));
    }

    #[cfg(not(windows))]
    #[test]
    fn scope_filter_prunes_dotfiles_when_hidden_excluded() {
        let temp = tempfile::tempdir().unwrap();
        let probe = probe_meta(&temp, ".hidden");
        let meta = fs::symlink_metadata(&probe).unwrap();
        let excluded = rules::build_exclusions("").unwrap();
        let filter = ScopeFilter {
            excluded: &excluded,
            include_hidden: false,
            include_system: true,
            quarantine: None,
            state_prefix: None,
            exe_prefix: None,
            protected_prefix: None,
            root_under_special: false,
        };
        assert!(filter.prunes(".hidden", ".hidden", &meta));
        assert!(!filter.prunes("visible", "visible", &meta));
    }

    #[cfg(unix)]
    #[test]
    fn scope_filter_prunes_links() {
        let temp = tempfile::tempdir().unwrap();
        let real = probe_meta(&temp, "real.txt");
        let link = temp.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let meta = fs::symlink_metadata(&link).unwrap();
        let excluded = rules::build_exclusions("").unwrap();
        let filter = ScopeFilter {
            excluded: &excluded,
            include_hidden: true,
            include_system: true,
            quarantine: None,
            state_prefix: None,
            exe_prefix: None,
            protected_prefix: None,
            root_under_special: false,
        };
        assert!(filter.prunes("link.txt", "link.txt", &meta));
    }

    #[test]
    fn special_prefixes_maps_inside_equal_and_outside_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state_inside = root.join("a/state");
        let exe_inside = root.join("bin");
        fs::create_dir_all(&state_inside).unwrap();
        fs::create_dir_all(&exe_inside).unwrap();
        let (state_prefix, exe_prefix, special) =
            special_prefixes(&root, Some(&state_inside), Some(&exe_inside));
        assert_eq!(state_prefix.as_deref(), Some("a/state"));
        assert_eq!(exe_prefix.as_deref(), Some("bin"));
        assert!(!special);
        // 状态目录即根：无前缀（整树剪枝走 root_under_special）。
        let (state_prefix, exe_prefix, special) =
            special_prefixes(&root, Some(&root), Some(&exe_inside));
        assert_eq!(state_prefix, None);
        assert_eq!(exe_prefix.as_deref(), Some("bin"));
        assert!(special);
        // 根位于状态目录之内：整树剪枝。
        let nested_root = state_inside.join("work");
        fs::create_dir(&nested_root).unwrap();
        let (state_prefix, _, special) = special_prefixes(&nested_root, Some(&state_inside), None);
        assert_eq!(state_prefix, None);
        assert!(special);
        // 两者都在根外：无剪枝。
        let outside = temp.path().join("elsewhere");
        fs::create_dir(&outside).unwrap();
        let (state_prefix, exe_prefix, special) =
            special_prefixes(&root, Some(&outside), Some(&outside));
        assert_eq!((state_prefix, exe_prefix, special), (None, None, false));
    }

    #[test]
    fn program_self_directory_hint_strips_extended_prefix() {
        let hint = program_self_directory_hint(std::path::Path::new(r"\\?\D:\app"));
        assert!(hint.contains(r"D:\app"), "{hint}");
        assert!(!hint.contains(r"\\?\"), "{hint}");
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    #[test]
    fn failed_git_boundary_check_aborts_processing() {
        let error = ensure_git_boundary_checked(Some("access denied")).unwrap_err();
        assert!(error.to_string().contains("H-06"));
        assert!(ensure_git_boundary_checked(None).is_ok());
    }

    // 覆盖 X-02 / X-10 / 附录 B：扫描入队与确认清点使用同一序数忽略大小写主干。
    // Windows 专属原因：Unicode 名称等价按产品平台的 Windows 序数语义判定。
    #[cfg(windows)]
    #[test]
    fn old_style_volume_queue_uses_ordinal_stems() {
        for names in [
            ["Ä.zip", "ä.z01"],
            ["ä.z01", "Ä.z02"],
            ["Ä.rar", "ä.r00"],
            ["ä.r00", "Ä.r01"],
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("data");
            let state = temp.path().join("state");
            fs::create_dir(&root).unwrap();
            for name in names {
                fs::write(root.join(name), b"original volume").unwrap();
            }
            let db = crate::db::Database::create(&state.join("tasks/probe")).unwrap();
            let mut job = Job {
                root: root.clone(),
                config: crate::config::Config::default(),
                context: crate::control::Context::default(),
                db,
                summary: crate::model::Summary::default(),
            };
            scan(&mut job, true, &state, None).unwrap();
            let queued: i64 = job
                .db
                .conn
                .query_row("SELECT COUNT(*) FROM archives", [], |row| row.get(0))
                .unwrap();
            assert_eq!(queued, 1, "同一老式分卷族只能入队一次：{names:?}");
            assert_eq!(job.summary.scanned, 2);
            assert_eq!(job.summary.errors, 0);
            for name in names {
                assert_eq!(fs::read(root.join(name)).unwrap(), b"original volume");
            }
        }
    }

    fn scan_job(
        root: &std::path::Path,
        state: &std::path::Path,
        config: crate::config::Config,
    ) -> Job {
        let db = crate::db::Database::create(&state.join("tasks/probe")).unwrap();
        Job {
            root: root.to_path_buf(),
            config,
            context: crate::control::Context::default(),
            db,
            summary: crate::model::Summary::default(),
        }
    }

    fn query_strings(job: &Job, sql: &str) -> std::collections::BTreeSet<String> {
        let mut stmt = job.db.conn.prepare(sql).unwrap();
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows.into_iter().collect()
    }

    // 覆盖 H-06/C-09/X-06：直接扫描只登记普通文件；Git 整树与隔离容器均不入盘点，
    // 压缩包入队一次，原始文件不被改动（迁移自根 contract_engine/git_boundaries 与 core/scan_classify 的扫描断言）。
    #[test]
    fn scan_records_plain_files_and_skips_git_and_quarantine_trees() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = temp.path().join("state");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(root.join("sub/b.txt"), b"bb").unwrap();
        fs::write(root.join("sub/pkg.zip"), b"zip-bytes").unwrap();
        fs::write(root.join("sub").join(QUARANTINE_DIR_NAME), b"").unwrap();
        fs::create_dir_all(root.join("proj/.git")).unwrap();
        fs::create_dir_all(root.join("proj/src")).unwrap();
        fs::write(root.join("proj/src/main.rs"), b"code").unwrap();
        fs::create_dir_all(root.join(QUARANTINE_DIR_NAME)).unwrap();
        fs::write(root.join(QUARANTINE_DIR_NAME).join("bad.zip"), b"bad").unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        let mut job = scan_job(&root, &state, crate::config::Config::default());
        scan(&mut job, true, &state, None).unwrap();
        assert_eq!(job.summary.scanned, 4);
        assert_eq!(job.summary.errors, 0);
        assert_eq!(
            query_strings(&job, "SELECT rel FROM files"),
            ["a.txt", "sub/b.txt", "sub/pkg.zip", "sub/解压失败"]
                .into_iter()
                .map(str::to_string)
                .collect()
        );
        let dirs = query_strings(&job, "SELECT rel FROM directories");
        assert!(dirs.contains("sub") && dirs.contains("empty"), "{dirs:?}");
        assert_eq!(
            query_strings(&job, "SELECT rel FROM archives"),
            ["sub/pkg.zip"].into_iter().map(str::to_string).collect()
        );
        assert_eq!(
            query_strings(&job, "SELECT rel FROM git_roots"),
            ["proj"].into_iter().map(str::to_string).collect()
        );
        assert_eq!(fs::read(root.join("proj/src/main.rs")).unwrap(), b"code");
        assert_eq!(
            fs::read(root.join(QUARANTINE_DIR_NAME).join("bad.zip")).unwrap(),
            b"bad"
        );
    }

    #[test]
    fn organizer_does_not_catalogue_files_when_root_is_below_quarantine() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(QUARANTINE_DIR_NAME).join("retry");
        let state = temp.path().join("state");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Thumbs.db"), b"keep").unwrap();
        let mut job = scan_job(&root, &state, crate::config::Config::default());
        scan(&mut job, false, &state, None).unwrap();
        assert!(query_strings(&job, "SELECT rel FROM files").is_empty());
        assert!(query_strings(&job, "SELECT reason FROM events")
            .iter()
            .any(|reason| reason.contains(QUARANTINE_DIR_NAME)));
    }

    // 覆盖 C-01（迁移自根 core/scan_classify.rs no_recursion_leaves_subdirectories_untouched 的扫描断言）
    #[test]
    fn scan_without_recursion_records_only_top_level_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = temp.path().join("state");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(root.join("sub/b.txt"), b"b").unwrap();
        let mut config = crate::config::Config::default();
        config.recursive = false;
        let mut job = scan_job(&root, &state, config);
        scan(&mut job, false, &state, None).unwrap();
        assert_eq!(job.summary.scanned, 1);
        assert_eq!(job.summary.errors, 0);
        assert_eq!(
            query_strings(&job, "SELECT rel FROM files"),
            ["a.txt"].into_iter().map(str::to_string).collect()
        );
    }

    #[test]
    fn scan_preserves_workspace_boundaries_and_reports_reduced_scope() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = root.join("app-state");
        let protected = root.join("protected");
        let owner = "11111111-1111-4111-8111-111111111111";
        let reserved = root.join(".jchtools-work").join(owner);
        let ordinary = root.join(".jchtools-work/user");
        let suspicious = root
            .join(".jchtools-work")
            .join("22222222-2222-4222-8222-222222222222");
        fs::create_dir_all(reserved.join("content")).unwrap();
        fs::write(reserved.join("OWNER"), owner).unwrap();
        fs::write(reserved.join("content/private.txt"), b"reserved").unwrap();
        fs::create_dir_all(suspicious.join("OWNER")).unwrap();
        fs::write(suspicious.join("private.txt"), b"suspicious").unwrap();
        fs::create_dir_all(&ordinary).unwrap();
        fs::write(ordinary.join("user.txt"), b"user").unwrap();
        fs::create_dir(&protected).unwrap();
        fs::write(protected.join("private.txt"), b"protected").unwrap();
        fs::write(root.join("excluded.tmp"), b"excluded").unwrap();
        fs::create_dir_all(root.join("repo/.Git")).unwrap();
        fs::write(root.join("repo/private.txt"), b"repo").unwrap();
        fs::write(root.join("视频"), b"user").unwrap();
        let config = crate::config::Config {
            include_hidden: true,
            include_system: false,
            exclusions: "*.tmp".into(),
            ..Default::default()
        };
        let root = fs::canonicalize(root).unwrap();
        let protected = fs::canonicalize(protected).unwrap();
        let mut job = scan_job(&root, &state, config);
        scan(&mut job, false, &state, Some(&protected)).unwrap();
        assert_eq!(job.db.get::<Vec<String>>("git_roots").unwrap(), ["repo"]);
        assert_eq!(
            query_strings(&job, "SELECT rel FROM files WHERE active=1"),
            [".jchtools-work/user/user.txt"]
                .into_iter()
                .map(str::to_string)
                .collect()
        );
        let taint = query_strings(&job, "SELECT rel FROM scan_taint");
        for relative in [
            "",
            ".jchtools-work/11111111-1111-4111-8111-111111111111",
            ".jchtools-work/22222222-2222-4222-8222-222222222222",
        ] {
            assert!(taint.contains(relative), "{taint:?}");
        }
        let audit = query_strings(&job, "SELECT reason FROM events")
            .into_iter()
            .collect::<Vec<_>>()
            .join("\n");
        for message in [
            "Windows 系统目录 1 项",
            "未包含系统属性资料",
            "排除规则生效（1 条）",
            "已跳过带所有权标记",
            "无法安全判定解压工作区",
            "已识别 1 个 Git 项目",
        ] {
            assert!(audit.contains(message), "{message}: {audit}");
        }
        assert_eq!(
            fs::read(reserved.join("content/private.txt")).unwrap(),
            b"reserved"
        );
        assert_eq!(
            fs::read(suspicious.join("private.txt")).unwrap(),
            b"suspicious"
        );
        assert_eq!(fs::read(root.join("视频")).unwrap(), b"user");
    }

    #[test]
    fn archive_scan_keeps_real_case_for_missing_nested_volume_representatives() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = temp.path().join("state");
        fs::create_dir_all(root.join("sub/folder.zip.002")).unwrap();
        for name in [
            "A.Part03.RAR",
            "A.Part02.RAR",
            "B.7Z.003",
            "B.7Z.002",
            "C.Z02",
            "C.Z03",
            "Complete.ZIP",
            "Complete.Z01",
        ] {
            fs::write(root.join("sub").join(name), b"volume").unwrap();
        }
        let mut job = scan_job(&root, &state, crate::config::Config::default());
        scan(&mut job, true, &state, None).unwrap();
        let queued = query_strings(&job, "SELECT rel FROM archives");
        assert!(queued.contains("sub/A.Part02.RAR"));
        assert!(queued.contains("sub/B.7Z.002"));
        assert!(queued.contains("sub/C.Z02") ^ queued.contains("sub/C.Z03"));
        assert!(queued.contains("sub/Complete.ZIP"));
        assert_eq!(queued.len(), 4, "{queued:?}");
        assert_eq!(job.summary.errors, 0);
    }

    #[test]
    fn scan_rolls_back_partial_persistence_after_a_file_record_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = temp.path().join("state");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/file.txt"), b"payload").unwrap();
        let mut job = scan_job(&root, &state, crate::config::Config::default());
        job.db
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_input BEFORE INSERT ON files
             BEGIN SELECT RAISE(ABORT, 'simulated storage rejection'); END;",
            )
            .unwrap();
        let err = scan(&mut job, false, &state, None).unwrap_err();
        assert!(format!("{err:#}").contains("simulated storage rejection"));
        assert!(
            job.db.conn.is_autocommit(),
            "a failed scan must not leave the database transaction open"
        );
        assert!(query_strings(&job, "SELECT rel FROM directories").is_empty());
        assert_eq!(fs::read(root.join("sub/file.txt")).unwrap(), b"payload");
    }

    #[test]
    fn deep_recursive_scan_still_records_the_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = temp.path().join("state");
        let rel = format!("{}leaf.txt", "d/".repeat(40));
        let leaf = root.join(&rel);
        fs::create_dir_all(leaf.parent().unwrap()).unwrap();
        fs::write(&leaf, b"leaf").unwrap();
        let mut job = scan_job(&root, &state, crate::config::Config::default());
        scan(&mut job, false, &state, None).unwrap();
        assert_eq!(
            query_strings(&job, "SELECT rel FROM files"),
            [rel].into_iter().collect()
        );
    }

    #[cfg(windows)]
    #[test]
    fn scan_skips_unrepresentable_paths_and_busy_files_without_skipping_siblings() {
        use std::os::windows::{ffi::OsStringExt as _, fs::OpenOptionsExt as _};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = temp.path().join("state");
        let hidden_name = std::ffi::OsString::from_wide(&[u16::from(b'x'), 0xd800]);
        let unknown = root.join(hidden_name);
        fs::create_dir_all(&unknown).unwrap();
        fs::write(unknown.join("unscanned.zip"), b"keep").unwrap();
        let locked = root.join("busy.zip");
        fs::write(&locked, b"busy").unwrap();
        fs::write(root.join("valid.zip"), b"queued").unwrap();
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();
        let mut job = scan_job(&root, &state, crate::config::Config::default());
        scan(&mut job, true, &state, None).unwrap();
        drop(handle);
        assert_eq!(job.summary.errors, 2);
        assert_eq!(
            query_strings(&job, "SELECT rel FROM archives"),
            ["valid.zip".into()].into_iter().collect()
        );
        assert!(query_strings(&job, "SELECT rel FROM scan_taint").contains(""));
        let reasons = query_strings(&job, "SELECT reason FROM events WHERE result='跳过'");
        assert!(
            reasons.iter().any(|reason| reason.contains("不能无损表示")),
            "{reasons:?}"
        );
        assert!(
            reasons.iter().any(|reason| reason.contains("os error 32")),
            "{reasons:?}"
        );
        assert_eq!(fs::read(&locked).unwrap(), b"busy");
        assert_eq!(fs::read(unknown.join("unscanned.zip")).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn scan_does_not_follow_symlinked_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = temp.path().join("state");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"secret").unwrap();
        fs::write(root.join("real.txt"), b"real").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linkdir")).unwrap();
        let mut job = scan_job(&root, &state, crate::config::Config::default());
        scan(&mut job, false, &state, None).unwrap();
        assert_eq!(job.summary.scanned, 1);
        assert_eq!(
            query_strings(&job, "SELECT rel FROM files"),
            ["real.txt"].into_iter().map(str::to_string).collect()
        );
        assert!(query_strings(&job, "SELECT reason FROM events")
            .iter()
            .any(|reason| reason.contains("链接") && reason.contains('1')));
        assert_eq!(fs::read(outside.join("secret.txt")).unwrap(), b"secret");
    }
}
