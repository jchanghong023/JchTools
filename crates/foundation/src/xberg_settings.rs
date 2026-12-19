//! XB-18：独立于任务库的应用设置。主程序和截图服务使用同一基础库。
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

/// 应用配置的唯一 SQLite schema，供共享设置使用。
pub const APP_SETTINGS_SCHEMA: &str = include_str!("app_settings.sql");

/// P-10：配置操作的开始和终态在默认 INFO 下可见，不记录数据库值或用户配置正文。
fn observe<T>(
    operation: &'static str,
    body: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let span = crate::logging::operation_span("xberg_settings", operation);
    let _entered = span.enter();
    let started = std::time::Instant::now();
    tracing::info!(event = "settings_operation_started", "配置操作开始");
    let result = body();
    let elapsed_ms = crate::logging::elapsed_ms(started);
    if result.is_ok() {
        tracing::info!(
            event = "settings_operation_completed",
            elapsed_ms,
            "配置操作完成"
        );
    } else {
        tracing::error!(
            event = "settings_operation_failed",
            stage = operation,
            error_type = "configuration",
            elapsed_ms,
            "配置操作失败"
        );
    }
    result
}

fn sqlite_failure(stage: &'static str, error: &rusqlite::Error) {
    tracing::error!(event = "settings_storage_failed", stage,
        error_type = ?error.sqlite_error_code(),
        error_code = error.sqlite_error().map(|code| code.extended_code),
        "配置数据库调用失败");
}

pub fn state_dir() -> Result<PathBuf, String> {
    let id = crate::logging::new_operation_id();
    let _scope =
        tracing::info_span!("state_directory", operation_id = %id, request_id = %id, attempt = 1)
            .entered();
    let started = std::time::Instant::now();
    tracing::debug!(
        event = "state_directory_requested",
        source = "ProjectDirs",
        "定位用户状态目录"
    );
    let result = state_dir_unlogged();
    let elapsed_ms = crate::logging::elapsed_ms(started);
    if let Ok(path) = &result {
        tracing::debug!(event = "state_directory_resolved", path = %path.display(), elapsed_ms, "状态目录已定位");
    } else {
        tracing::error!(
            event = "state_directory_failed",
            stage = "resolve",
            elapsed_ms,
            "无法定位状态目录"
        );
    }
    result
}

/// 日志写入线程及后台停止诊断使用：避免递归入队或在停止事件中附带完整本机路径。
pub fn state_dir_unlogged() -> Result<PathBuf, String> {
    if let Some(path) = test_directory_override(cfg!(any(test, feature = "test-hooks")), |key| {
        std::env::var_os(key)
    })? {
        return Ok(path);
    }
    default_state_dir()
}

fn default_state_dir() -> Result<PathBuf, String> {
    directories_next::ProjectDirs::from("", "", "JchTools")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .ok_or_else(|| "无法定位秒启工具箱用户配置目录".into())
}

/// 显式测试策略只负责隔离根；生产策略不查询这些环境变量。
// 大文件按域拆分：目录发现与 SQLite 存取在子模块；对外 API 经本入口 re-export。
mod discovery;
#[cfg(all(windows, feature = "realtest"))]
mod readonly;
mod store;
#[cfg(all(windows, feature = "realtest"))]
pub use readonly::{check_local_realtest_path, readonly_effective_directory};

pub use discovery::{application_directory, bundled_directory};
#[cfg(test)]
use discovery::{test_bundle_override, BundleOverride};
use discovery::{test_directory_override, valid_runtime_directory};
use store::{legacy_directory_value, read_legacy, write_legacy_directory};
pub use store::{open, open_with_timeout};

/// 仅首次迁移旧文本。SQLite 有值时不读取旧文本，迁移失败不删除原件。
pub fn load() -> Result<Option<PathBuf>, String> {
    observe("load", || {
        let result = load_inner();
        if let Ok(value) = &result {
            tracing::debug!(
                event = "settings_loaded",
                configured = value.is_some(),
                "共享运行目录配置已读取"
            );
        }
        result
    })
}

fn load_inner() -> Result<Option<PathBuf>, String> {
    let root = state_dir()?;
    let db = open(&root)?;
    load_from_db(&root, &db)
}

fn load_from_db(root: &Path, db: &Connection) -> Result<Option<PathBuf>, String> {
    let read = || {
        db.query_row(
            "SELECT value FROM app_settings WHERE key='xberg_directory'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
    };
    if let Some(value) = read().map_err(|e| {
        sqlite_failure("read_directory", &e);
        format!("读取 Xberg 配置失败：{e}")
    })? {
        if value.trim().is_empty() {
            return Err("已保存的 Xberg 配置为空".into());
        }
        let path = PathBuf::from(value);
        if !path.is_absolute() {
            return Err("已保存的 Xberg 目录不是绝对路径，请重新保存".into());
        }
        return Ok(Some(path));
    }
    let Some(value) = read_legacy(root)? else {
        return Ok(None);
    };
    let value = legacy_directory_value(&value)?;
    if !write_legacy_directory(db, value) {
        return Ok(Some(PathBuf::from(value)));
    }
    read().map(|value| value.map(PathBuf::from)).map_err(|e| {
        sqlite_failure("read_migrated_directory", &e);
        format!("读取迁移后的配置失败：{e}")
    })
}

/// 旧来源记录分别保留，全部功能只读取一个当前来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Custom,
    Downloaded,
    Bundled,
}
impl Source {
    fn key(self) -> &'static str {
        match self {
            Self::Custom => "xberg_custom_directory",
            Self::Downloaded => "xberg_downloaded_directory",
            Self::Bundled => "xberg_bundled_directory",
        }
    }
    fn value(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Downloaded => "downloaded",
            Self::Bundled => "bundled",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub source: Source,
    pub custom: Option<PathBuf>,
    pub downloaded: Option<PathBuf>,
    pub bundled: Option<PathBuf>,
    /// 旧文本仍可使用，但迁入 SQLite 尚未保存；不得呈现为迁移成功。
    pub migration_warning: Option<String>,
}

impl Settings {
    pub fn directory(&self) -> Option<&Path> {
        match self.source {
            Source::Custom => self.custom.as_deref(),
            Source::Downloaded => self.downloaded.as_deref(),
            Source::Bundled => self.bundled.as_deref(),
        }
    }
}

/// 兼容旧 SQLite 与文本配置；失效路径仍保留供用户修复。
pub fn settings() -> Result<Settings, String> {
    observe("read_sources", || {
        let result = settings_inner();
        if let Ok(value) = &result {
            tracing::debug!(
                event = "settings_sources_loaded",
                source = value.source.value(),
                custom_present = value.custom.is_some(),
                downloaded_present = value.downloaded.is_some(),
                bundled_present = value.bundled.is_some(),
                custom = ?value.custom.as_deref().map(|p| p.display().to_string()),
                downloaded = ?value.downloaded.as_deref().map(|p| p.display().to_string()),
                bundled = ?value.bundled.as_deref().map(|p| p.display().to_string()),
                "共享运行目录来源已读取"
            );
        }
        result
    })
}

fn settings_inner() -> Result<Settings, String> {
    let root = state_dir()?;
    let db = open(&root)?;
    settings_from_db(&db, || read_legacy(&root), true)
}

fn migrate_legacy_for_settings(
    db: &Connection,
    load_legacy: impl FnOnce() -> Result<Option<String>, String>,
    persist: bool,
) -> Result<(Option<PathBuf>, Option<String>), String> {
    let configured: Option<String> = db
        .query_row(
            "SELECT key FROM app_settings WHERE key IN ('xberg_directory','xberg_source') LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取旧 Xberg 配置状态失败：{error}"))?;
    if configured.is_some() {
        return Ok((None, None));
    }
    let Some(value) = load_legacy()? else {
        return Ok((None, None));
    };
    let value = value.trim();
    let migration_warning = if persist
        && !value.is_empty()
        && Path::new(value).is_absolute()
        && !write_legacy_directory(db, value)
    {
        Some("旧配置迁入尚未保存，继续使用原有效目录；请检查配置存储后重试".into())
    } else {
        None
    };
    Ok((Some(PathBuf::from(value)), migration_warning))
}

fn settings_from_db(
    db: &Connection,
    load_legacy: impl FnOnce() -> Result<Option<String>, String>,
    persist: bool,
) -> Result<Settings, String> {
    // 旧文本迁移在读事务外完成；无效路径仍保留，不阻止随包目录发现。
    let (legacy, migration_warning) = migrate_legacy_for_settings(db, load_legacy, persist)?;
    // 来源和所有路径必须来自同一提交，不能混入另一进程刚保存的字段。
    let tx = db.unchecked_transaction().map_err(|e| {
        sqlite_failure("begin_read_sources", &e);
        format!("开始读取 Xberg 来源配置失败：{e}")
    })?;
    let read = |key: &str| -> Result<Option<String>, String> {
        tx.query_row(
            "SELECT value FROM app_settings WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| {
            sqlite_failure("read_sources", &e);
            format!("读取 Xberg 配置失败：{e}")
        })
    };
    let source = match read("xberg_source")?.as_deref() {
        None | Some("custom") => Source::Custom,
        Some("downloaded") => Source::Downloaded,
        Some("bundled") => Source::Bundled,
        Some(_) => return Err("保存的 Xberg 来源无效，请重新选择".into()),
    };
    let legacy_directory = read("xberg_directory")?.map(PathBuf::from).or(legacy);
    let saved = Settings {
        source,
        custom: read(Source::Custom.key())?.map(PathBuf::from).or_else(|| {
            (source == Source::Custom)
                .then_some(legacy_directory)
                .flatten()
        }),
        downloaded: read(Source::Downloaded.key())?.map(PathBuf::from),
        bundled: read(Source::Bundled.key())?.map(PathBuf::from),
        migration_warning,
    };
    tx.commit().map_err(|e| {
        sqlite_failure("finish_read_sources", &e);
        format!("完成读取 Xberg 来源配置失败：{e}")
    })?;
    Ok(saved)
}

pub fn select(source: Source) -> Result<(), String> {
    let config = settings()?;
    let path = match source {
        Source::Custom => config.custom,
        Source::Downloaded => config.downloaded,
        Source::Bundled => config.bundled,
    }
    .ok_or("该来源尚无已保存的目录")?;
    save_source(source, &path)
}

/// 目录与来源在同一 SQLite 事务内落盘，失败不改写有效配置。
pub fn save_source(source: Source, path: &Path) -> Result<(), String> {
    observe("save_source", || {
        let result = save_source_inner(source, path);
        if result.is_ok() {
            tracing::info!(
                event = "settings_source_saved",
                source = source.value(),
                path = %path.display(),
                "共享运行目录来源已保存"
            );
        }
        result
    })
}

fn active_directory_in_transaction(db: &Connection) -> Result<Option<PathBuf>, String> {
    let read = |key: &str| -> Result<Option<String>, String> {
        db.query_row(
            "SELECT value FROM app_settings WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取 Xberg 当前来源失败：{error}"))
    };
    let source = match read("xberg_source")?.as_deref() {
        None | Some("custom") => Source::Custom,
        Some("downloaded") => Source::Downloaded,
        Some("bundled") => Source::Bundled,
        Some(_) => return Err("保存的 Xberg 来源无效，未覆盖原配置".into()),
    };
    let value = read(source.key())?;
    let value = if value.is_none() && source == Source::Custom {
        read("xberg_directory")?
    } else {
        value
    };
    Ok(value.map(PathBuf::from))
}

fn save_source_inner(source: Source, path: &Path) -> Result<(), String> {
    save_directory(source, path, false).map(|_| ())
}

fn save_directory(source: Source, path: &Path, preserve_valid: bool) -> Result<PathBuf, String> {
    tracing::debug!(
        event = "settings_save_stage",
        stage = "validate_directory",
        "校验保存的目录"
    );
    if !path.is_absolute() || !path.is_dir() || !path.join("xberg.exe").is_file() {
        return Err("请选择包含 xberg.exe 的有效绝对目录".into());
    }
    let path = std::fs::canonicalize(path).map_err(|e| {
        tracing::error!(event = "settings_storage_failed", stage = "canonicalize_directory", error_type = ?e.kind(), error_code = ?e.raw_os_error(), "解析共享运行目录失败");
        format!("解析 Xberg 目录失败：{e}")
    })?;
    let text = path.to_str().ok_or("Xberg 路径无法编码为 Unicode")?;
    let root = state_dir()?;
    let mut db = open(&root)?;
    let tx = db.transaction().map_err(|e| {
        tracing::error!(event = "settings_storage_failed", stage = "begin_transaction", error_type = ?e.sqlite_error_code(), "开始配置保存事务失败");
        e.to_string()
    })?;
    let current = active_directory_in_transaction(&tx)?;
    if preserve_valid {
        if let Some(current) = current {
            if valid_runtime_directory(&current)? {
                return Ok(current);
            }
        }
    }
    // 切换来源前保留旧版唯一目录；迁移失败时整个事务回滚。
    tx.execute("INSERT OR IGNORE INTO app_settings(key,value) SELECT 'xberg_custom_directory',value FROM app_settings WHERE key='xberg_directory' AND (NOT EXISTS(SELECT 1 FROM app_settings WHERE key='xberg_source') OR EXISTS(SELECT 1 FROM app_settings WHERE key='xberg_source' AND value='custom'))", [])
        .map_err(|e| { sqlite_failure("migrate_legacy_source", &e); e.to_string() })?;
    if source != Source::Custom {
        let migrate_text: bool = tx
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM app_settings WHERE key IN ('xberg_source','xberg_custom_directory'))",
                [],
                |row| row.get(0),
            )
            .map_err(|e| { sqlite_failure("read_legacy_source", &e); format!("读取旧 Xberg 来源配置失败：{e}") })?;
        if migrate_text {
            if let Some(value) = read_legacy(&root)? {
                let value = value.trim();
                tx.execute(
                    "INSERT INTO app_settings(key,value) VALUES('xberg_custom_directory',?1)",
                    [value],
                )
                .map_err(|e| {
                    sqlite_failure("migrate_custom_directory", &e);
                    format!("迁移旧 Xberg 用户目录失败：{e}")
                })?;
            }
        }
    }
    for (key, value) in [
        (source.key(), text),
        ("xberg_source", source.value()),
        ("xberg_directory", text),
    ] {
        tx.execute("INSERT INTO app_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [key, value])
            .map_err(|e| {
                tracing::error!(event = "settings_storage_failed", stage = "write_settings", error_type = ?e.sqlite_error_code(), "写入配置失败");
                format!("保存 Xberg 配置失败：{e}")
            })?;
    }
    tx.commit().map_err(|e| {
        tracing::error!(event = "settings_storage_failed", stage = "commit_transaction", error_type = ?e.sqlite_error_code(), "提交配置事务失败");
        format!("提交 Xberg 配置失败：{e}")
    })?;
    Ok(path)
}

pub fn save(path: &Path) -> Result<(), String> {
    save_source(Source::Custom, path)
}

/// 有效旧来源优先；仅在其失效或不存在时建立随包默认配置。
pub fn effective_directory() -> Result<Option<PathBuf>, String> {
    effective_directory_with_warning().map(|(directory, _)| directory)
}

/// 目录和迁移警告来自同一次配置读取。
pub fn effective_directory_with_warning() -> Result<(Option<PathBuf>, Option<String>), String> {
    let config = settings()?;
    let directory = match config.directory() {
        Some(path) if valid_runtime_directory(path)? => Some(path.to_path_buf()),
        _ => bundled_directory()?
            .map(|bundled| {
                observe("save_source", || {
                    save_directory(Source::Bundled, &bundled, true)
                })
            })
            .transpose()?,
    };
    Ok((directory, config.migration_warning))
}

/// 在代理确认安全切换后保存随包来源；旧用户/下载来源不被删除。
pub fn save_bundled_directory(path: &Path) -> Result<(), String> {
    save_source(Source::Bundled, path)
}

pub fn required() -> Result<PathBuf, String> {
    effective_directory()?.ok_or_else(|| {
        "未找到有效的 Xberg 运行目录：请在设置页检查状态，并从安装包修复随包资产".into()
    })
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
mod tests {
    use super::test_directory_override;
    use std::ffi::OsString;
    use std::path::PathBuf;

    // 覆盖 CA-05：后台可选择不等待争用，旧调用方仍保留五秒等待策略。
    #[test]
    fn caller_selected_busy_timeout_preserves_default_and_allows_fail_fast() {
        let root = tempfile::tempdir().unwrap();
        let default = super::open(root.path()).unwrap();
        let timeout: u64 = default
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0))
            .unwrap()
            .unsigned_abs();
        assert_eq!(timeout, 5000);
        let immediate = super::open_with_timeout(root.path(), std::time::Duration::ZERO).unwrap();
        let timeout: u64 = immediate
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0))
            .unwrap()
            .unsigned_abs();
        assert_eq!(timeout, 0);
        drop(immediate);
        default.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(super::open_with_timeout(root.path(), std::time::Duration::ZERO).is_err());
        default.execute_batch("ROLLBACK").unwrap();
        assert!(super::open_with_timeout(root.path(), std::time::Duration::ZERO).is_ok());
    }

    // 覆盖 XB-18/XB-21：生产策略不读取任何测试环境变量，不能重定向配置。
    #[test]
    fn production_directory_policy_ignores_test_environment() {
        let override_root =
            test_directory_override(false, |_| panic!("生产策略不能访问测试环境变量"));
        assert_eq!(override_root, Ok(None));
    }

    // 覆盖 XB-18：隔离测试可显式选择根目录，且不触碰真实用户配置。
    #[test]
    fn explicit_test_directory_policy_preserves_isolation() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("synthetic-jchtools-state");
        assert_eq!(
            test_directory_override(true, |key| {
                (key == "JCHTOOLS_TEST_STATE_DIR").then(|| root.clone().into_os_string())
            }),
            Ok(Some(root))
        );
        assert!(test_directory_override(true, |key| {
            (key == "JCHTOOLS_TEST_STATE_DIR").then(|| OsString::from("relative-state"))
        })
        .is_err());
    }

    #[test]
    fn bundled_discovery_policy_isolates_real_installations() {
        assert_eq!(
            super::test_bundle_override(false, |_| panic!("生产策略不得读取测试环境变量")),
            Ok(super::BundleOverride::Unchanged)
        );
        for key in [
            "JCHTOOLS_TEST_STATE_DIR",
            "JCHTOOLS_MARKDOWN_TEST_ASSET_ROOT",
            "JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT",
        ] {
            assert_eq!(
                super::test_bundle_override(true, |name| {
                    (name == key).then(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("isolated-state").into_os_string())
                }),
                Ok(super::BundleOverride::Isolated(None)),
                "隔离状态必须禁用真实程序目录和安装注册表"
            );
        }
        let bundled = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("isolated-bundle");
        assert_eq!(
            super::test_bundle_override(true, |key| {
                (key == "JCHTOOLS_TEST_BUNDLED_XBERG_DIR")
                    .then(|| bundled.clone().into_os_string())
            }),
            Ok(super::BundleOverride::Isolated(Some(bundled)))
        );
        assert!(super::test_bundle_override(true, |key| {
            (key == "JCHTOOLS_TEST_BUNDLED_XBERG_DIR")
                .then(|| OsString::from("relative-bundle"))
        }).is_err());
    }

    #[test]
    fn sibling_bundle_precedes_installed_registry_directory() {
        let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap().parent().unwrap();
        let workspace = repository.join(".tmp/foundation-bundle-discovery");
        assert!(std::process::Command::new("python")
            .arg(repository.join("scripts/make_tmp.py"))
            .args(["workspace", "--destination"])
            .arg(&workspace)
            .current_dir(repository)
            .status().unwrap().success());
        let root = tempfile::tempdir_in(workspace).unwrap();
        let portable = root.path().join("portable");
        let installed = root.path().join("installed");
        for directory in [&portable, &installed] {
            std::fs::create_dir_all(directory.join("xberg")).unwrap();
            std::fs::write(directory.join("xberg/xberg.exe"), b"discovery fixture").unwrap();
        }
        assert_eq!(
            super::discovery::discover_bundle(&portable.join("JchTools.exe"), None, || panic!("有效的同目录随包版本不得读取注册表")).unwrap(),
            Some(portable.join("xberg"))
        );
        std::fs::remove_file(portable.join("xberg/xberg.exe")).unwrap();
        assert!(super::discovery::discover_bundle(
            &portable.join("JchTools.exe"), None,
            || panic!("普通便携入口不得读取另一安装"),
        ).unwrap().is_none());
        // 旧测试的无条件回退策略不再适用；仅 WindowsApps 独立命令允许回退。
        let aliases = root.path().join("Microsoft/WindowsApps");
        std::fs::create_dir_all(&aliases).unwrap();
        let command = aliases.join("jchocr.exe");
        assert_eq!(
            super::discovery::discover_bundle(&command, Some(&aliases), || Ok(Some(installed.clone()))).unwrap(),
            Some(installed.join("xberg"))
        );
        assert!(super::discovery::discover_bundle(&command, Some(&aliases), || Err("注册表读取失败".into())).is_err());
        assert!(super::discovery::discover_bundle(&command, Some(&aliases), || Ok(None)).unwrap().is_none());
    }

    // XB-18/XB-20/XB-21：当前安装缺少本包引擎时，不能悄悄采用另一安装。
    // 这里只构造发现所需的目录项，不执行引擎，也不读取真实用户注册表。
    #[test]
    fn review_f33_missing_local_bundle_does_not_select_registered_installation() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("other-installation");
        std::fs::create_dir_all(installed.join("xberg")).unwrap();
        std::fs::write(installed.join("xberg/xberg.exe"), b"directory discovery fixture").unwrap();
        for package in ["portable", "regular-installation"] {
            let executable_directory = root.path().join(package);
            std::fs::create_dir_all(executable_directory.join("xberg")).unwrap();
            let discovered = super::discovery::discover_bundle(&executable_directory.join("JchTools.exe"), None, || {
                panic!("非 WindowsApps 命令不得读取注册表：{}", installed.display())
            }).unwrap();
            assert_eq!(
                discovered, None,
                "本包缺少 xberg.exe 必须保留缺失状态，不能隐式选择另一安装：{package}"
            );
        }
    }

    // XB-18：WindowsApps 中的独立命令没有同目录引擎，仍允许定位安装器登记的目录。
    #[test]
    fn review_f33_windowsapps_command_directory_can_discover_registered_installation() {
        let root = tempfile::tempdir().unwrap();
        let aliases = root.path().join("Microsoft/WindowsApps");
        let installed = root.path().join("installed");
        std::fs::create_dir_all(&aliases).unwrap();
        std::fs::create_dir_all(installed.join("xberg")).unwrap();
        std::fs::write(installed.join("xberg/xberg.exe"), b"directory discovery fixture").unwrap();
        assert_eq!(
            super::discovery::discover_bundle(&aliases.join("jchocr.exe"), Some(&aliases), || Ok(Some(installed.clone()))).unwrap(),
            Some(installed.join("xberg"))
        );
    }

    #[test]
    fn review_f33_registry_fallback_requires_exact_command_and_actual_windowsapps() {
        let root = tempfile::tempdir().unwrap();
        let aliases = root.path().join("actual/Microsoft/WindowsApps");
        let imitation = root.path().join("other/Microsoft/WindowsApps");
        std::fs::create_dir_all(&aliases).unwrap();
        std::fs::create_dir_all(&imitation).unwrap();
        for executable in [
            aliases.join("JchTools.exe"),
            aliases.join("jchocr-other.exe"),
            imitation.join("jchocr.exe"),
            root.path().join("jchocr.exe"),
        ] {
            assert!(super::discovery::discover_bundle(&executable, Some(&aliases), || {
                panic!("仅真实 WindowsApps 中的独立 jchocr 可读取注册表")
            }).unwrap().is_none());
        }
    }

    // 覆盖 XB-18/XB-21：另一进程在来源与路径读取之间提交时，只能返回同一提交快照。
    #[test]
    fn source_paths_are_read_from_one_committed_snapshot() {
        use rusqlite::{ffi, Connection};
        use std::os::raw::{c_char, c_int, c_void};

        struct Switch<'a> {
            writer: &'a Connection,
            selects: usize,
            error: Option<rusqlite::Error>,
        }
        unsafe extern "C" fn switch_before_custom_read(
            context: *mut c_void,
            action: c_int,
            _: *const c_char,
            _: *const c_char,
            _: *const c_char,
            _: *const c_char,
        ) -> c_int {
            // 安全：回调仅在本线程 prepare 内同步调用，context 存活至显式注销。
            let switch = unsafe { &mut *context.cast::<Switch<'_>>() };
            if action == ffi::SQLITE_SELECT {
                switch.selects += 1;
                if switch.selects == 3 {
                    switch.error = switch
                        .writer
                        .execute_batch(
                            "BEGIN IMMEDIATE;
                             UPDATE app_settings SET value='downloaded' WHERE key='xberg_source';
                             UPDATE app_settings SET value='C:/new-downloaded'
                                 WHERE key IN ('xberg_directory','xberg_downloaded_directory');
                             COMMIT;",
                        )
                        .err();
                    if switch.error.is_some() {
                        return ffi::SQLITE_DENY;
                    }
                }
            }
            ffi::SQLITE_OK
        }

        let root = tempfile::tempdir().unwrap();
        let reader = super::open(root.path()).unwrap();
        reader
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 INSERT INTO app_settings(key,value) VALUES
                     ('xberg_source','custom'),
                     ('xberg_directory','C:/old-custom'),
                     ('xberg_custom_directory','C:/old-custom'),
                     ('xberg_downloaded_directory','C:/old-downloaded');",
            )
            .unwrap();
        let writer = super::open(root.path()).unwrap();
        let mut switch = Switch {
            writer: &writer,
            selects: 0,
            error: None,
        };
        // 使用原生 authorizer 仅控制提交点，不额外开启生产 rusqlite 特性。
        let installed = unsafe {
            ffi::sqlite3_set_authorizer(
                reader.handle(),
                Some(switch_before_custom_read),
                (&mut switch as *mut Switch<'_>).cast(),
            )
        };
        assert_eq!(installed, ffi::SQLITE_OK);
        let saved = super::settings_from_db(&reader, || super::read_legacy(root.path()), true);
        let removed = unsafe {
            ffi::sqlite3_set_authorizer(reader.handle(), None, std::ptr::null_mut())
        };
        assert_eq!(removed, ffi::SQLITE_OK);
        assert!(switch.selects >= 3, "必须经过指定的跨提交读取边界");
        assert!(switch.error.is_none(), "第二连接必须成功提交来源切换");
        let saved = saved.unwrap();
        assert_eq!(saved.source, super::Source::Custom);
        assert_eq!(saved.custom, Some(PathBuf::from("C:/old-custom")));
        assert_eq!(
            saved.downloaded,
            Some(PathBuf::from("C:/old-downloaded")),
            "不能混入来源切换后才提交的下载路径"
        );
        let latest =
            super::settings_from_db(&reader, || super::read_legacy(root.path()), true).unwrap();
        assert_eq!(latest.source, super::Source::Downloaded);
        assert_eq!(
            latest.downloaded,
            Some(PathBuf::from("C:/new-downloaded"))
        );
    }
}
