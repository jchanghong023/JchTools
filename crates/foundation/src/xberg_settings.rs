//! XB-18：独立于任务库的应用设置。主程序和截图服务使用同一基础库。
use std::fs::{self, File, TryLockError};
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

use crate::app_paths::state_dir;
#[cfg(test)]
use crate::app_paths::test_directory_override;
// 大文件按域拆分：目录发现与 SQLite 存取在子模块；对外 API 经本入口 re-export。
mod discovery;
mod store;

pub use discovery::bundled_directory;
#[cfg(test)]
use discovery::{test_bundle_override, BundleOverride};
use discovery::valid_runtime_directory;
use store::{legacy_directory_value, read_legacy, write_legacy_directory};
pub use store::{config_path, open, open_with_timeout};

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
    let migration_warning = if !value.is_empty()
        && Path::new(value).is_absolute()
        && (!persist || !write_legacy_directory(db, value))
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
            return Ok(current);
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

/// 只读选择；独立命令或登录预热不能写入设置或迁移用户数据。
pub fn effective_directory() -> Result<Option<PathBuf>, String> {
    effective_directory_with_warning().map(|(directory, _)| directory)
}

/// 目录和迁移警告来自同一次配置读取。
pub fn effective_directory_with_warning() -> Result<(Option<PathBuf>, Option<String>), String> {
    let selection = runtime_selection()?;
    Ok((selection.active, selection.warning))
}

/// 原保存路径只可用作离线迁移来源；所有推理只能使用 `active`。
pub struct RuntimeSelection {
    pub active: Option<PathBuf>,
    pub configured: Option<PathBuf>,
    pub warning: Option<String>,
}

pub fn runtime_selection() -> Result<RuntimeSelection, String> {
    let root = state_dir()?;
    let config = if let Some(db) = store::open_read_only(&root)? {
        settings_from_db(&db, || read_legacy(&root), false)?
    } else {
        let custom = read_legacy(&root)?.map(|value| PathBuf::from(value.trim()));
        Settings {
            source: Source::Custom,
            migration_warning: custom.as_deref().filter(|path| path.is_absolute())
                .map(|_| "旧配置尚未保存；当前只读取原配置".into()),
            custom,
            downloaded: None,
            bundled: None,
        }
    };
    resolve_runtime_selection(config, bundled_directory)
}

fn resolve_runtime_selection(
    config: Settings,
    discover: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<RuntimeSelection, String> {
    let configured = match config.source {
        Source::Bundled => config.bundled,
        Source::Downloaded => config.downloaded,
        Source::Custom => config.custom,
    };
    if let Some(path) = &configured {
        if valid_runtime_directory(path)? {
            return Ok(RuntimeSelection {
                active: Some(path.clone()),
                configured,
                warning: config.migration_warning,
            });
        }
    }
    let active = discover()?
        .map(|path| path.canonicalize().map_err(|error| format!("无法核实随包 Xberg 目录：{error}")))
        .transpose()?;
    let warning = if configured.is_some() {
        Some("已保存的 Xberg 目录不可用；未改写原配置，请在设置页检查".into())
    } else {
        config.migration_warning
    };
    Ok(RuntimeSelection { active, configured, warning })
}

/// 在首次选择运行目录前取得，直到整项已开始的工作结束才释放。
pub fn runtime_work_lease() -> Result<File, String> {
    runtime_lease(&state_dir()?, false)
}

/// 在目录切换前非阻塞取得，直到运行实例与设置的切换均已收尾。
pub fn runtime_switch_lease() -> Result<File, String> {
    runtime_lease(&state_dir()?, true)
}

fn runtime_lease(root: &Path, switching: bool) -> Result<File, String> {
    fs::create_dir_all(root).map_err(|error| format!("创建共享目录使用锁位置失败：{error}"))?;
    let mut options = fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    let file = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("xberg-runtime-use.lock"))
        .map_err(|error| format!("打开共享目录使用锁失败：{error}"))?;
    let lock = if switching { file.try_lock() } else { file.try_lock_shared() };
    match lock {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) if switching => {
            Err("仍有已开始的工作使用共享目录，暂不迁移；原配置不变".into())
        }
        Err(TryLockError::WouldBlock) => Err("正在切换共享目录，请稍后重试本次工作".into()),
        Err(TryLockError::Error(error)) => Err(format!("锁定共享目录失败：{error}")),
    }
}

/// 仅普通前台首帧之后：迁移共享配置并为未配置用户记录随包默认值。
pub fn initialize() -> Result<(), String> {
    let config = settings()?;
    if config.directory().is_none() {
        if let Some(bundled) = bundled_directory()? {
            observe("save_source", || save_directory(Source::Bundled, &bundled, true))?;
        }
    }
    Ok(())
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

    #[test]
    fn directory_switch_waits_for_all_existing_work_but_does_not_serialize_work() {
        let state = tempfile::tempdir().unwrap();
        let cli = super::runtime_lease(state.path(), false).unwrap();
        let batch = super::runtime_lease(state.path(), false).unwrap();
        assert!(super::runtime_lease(state.path(), true).unwrap_err().contains("原配置"));
        drop(cli);
        assert!(super::runtime_lease(state.path(), true).is_err());
        drop(batch);

        let switch = super::runtime_lease(state.path(), true).unwrap();
        assert!(super::runtime_lease(state.path(), false).unwrap_err().contains("切换"));
        drop(switch);
        assert!(super::runtime_lease(state.path(), false).is_ok());
    }

    #[test]
    fn invalid_saved_runtime_is_available_only_as_migration_source() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let _isolation = IsolatedState::new(&state);
        let old = runtime_dir(root.path(), "old").canonicalize().unwrap();
        let new = runtime_dir(root.path(), "new").canonicalize().unwrap();
        super::save(&old).unwrap();
        std::fs::remove_file(old.join("xberg.exe")).unwrap();
        let config = super::settings().unwrap();
        let selection = super::resolve_runtime_selection(config, || Ok(Some(new.clone()))).unwrap();
        assert_eq!(selection.active, Some(new));
        assert_eq!(selection.configured, Some(old));
        assert!(selection.warning.unwrap().contains("不可用"));
    }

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
        let root = tempfile::tempdir().unwrap();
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

    // XB-18：WindowsApps 中的独立命令只用登记的安装载荷。
    #[test]
    fn review_f33_windowsapps_command_directory_can_discover_registered_installation() {
        let root = tempfile::tempdir().unwrap();
        let aliases = root.path().join("Microsoft/WindowsApps");
        let installed = root.path().join("installed");
        std::fs::create_dir_all(aliases.join("xberg")).unwrap();
        std::fs::write(aliases.join("xberg/xberg.exe"), b"not part of the registered installation").unwrap();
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

    struct IsolatedState {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: Vec<(&'static str, Option<OsString>)>,
    }

    impl IsolatedState {
        fn new(root: &std::path::Path) -> Self {
            let lock = crate::test_support::env_lock()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = [
                "JCHTOOLS_TEST_STATE_DIR",
                "JCHTOOLS_MARKDOWN_TEST_ASSET_ROOT",
                "JCHTOOLS_TEST_BUNDLED_XBERG_DIR",
            ]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect::<Vec<_>>();
            std::env::set_var("JCHTOOLS_TEST_STATE_DIR", root);
            std::env::remove_var("JCHTOOLS_MARKDOWN_TEST_ASSET_ROOT");
            std::env::remove_var("JCHTOOLS_TEST_BUNDLED_XBERG_DIR");
            Self { _lock: lock, previous }
        }
    }

    impl Drop for IsolatedState {
        fn drop(&mut self) {
            for (key, value) in &self.previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn runtime_dir(parent: &std::path::Path, name: &str) -> PathBuf {
        let directory = parent.join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("xberg.exe"), b"fixture").unwrap();
        directory
    }

    fn write_legacy(root: &std::path::Path, contents: &str) {
        let directory = root.join("markdown-assets");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("xberg-runtime-path.txt"), contents).unwrap();
    }

    #[test]
    fn load_from_db_validates_stored_and_legacy_values() {
        let root = tempfile::tempdir().unwrap();
        let _guard = IsolatedState::new(root.path());
        let db = super::open(root.path()).unwrap();
        assert_eq!(super::load_from_db(root.path(), &db).unwrap(), None);

        db.execute(
            "INSERT INTO app_settings(key,value) VALUES('xberg_directory','')",
            [],
        )
        .unwrap();
        assert!(super::load_from_db(root.path(), &db).is_err());
        db.execute(
            "UPDATE app_settings SET value='relative/path' WHERE key='xberg_directory'",
            [],
        )
        .unwrap();
        assert!(super::load_from_db(root.path(), &db).is_err());

        let stored = root.path().join("stored-runtime");
        db.execute(
            "UPDATE app_settings SET value=?1 WHERE key='xberg_directory'",
            [stored.to_string_lossy().into_owned()],
        )
        .unwrap();
        write_legacy(root.path(), "relative-garbage");
        assert_eq!(
            super::load_from_db(root.path(), &db).unwrap(),
            Some(stored.clone()),
            "SQLite 有值时不读取旧文本"
        );

        db.execute("DELETE FROM app_settings WHERE key='xberg_directory'", [])
            .unwrap();
        assert!(super::load_from_db(root.path(), &db).is_err());
        write_legacy(root.path(), "  \n");
        assert!(super::load_from_db(root.path(), &db).is_err());

        let legacy = root.path().join("legacy-runtime");
        write_legacy(root.path(), &format!(" {}\n", legacy.display()));
        assert_eq!(
            super::load_from_db(root.path(), &db).unwrap(),
            Some(legacy.clone())
        );
        let migrated: String = db
            .query_row(
                "SELECT value FROM app_settings WHERE key='xberg_directory'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(migrated, legacy.to_string_lossy());
    }

    #[test]
    fn settings_from_db_migrates_legacy_once_and_validates_source() {
        let root = tempfile::tempdir().unwrap();
        let db = super::open(root.path()).unwrap();
        let legacy = root.path().join("legacy-runtime");
        let legacy_text = legacy.to_string_lossy().into_owned();

        let saved = super::settings_from_db(&db, || Ok(Some(legacy_text.clone())), false).unwrap();
        assert_eq!(saved.source, super::Source::Custom);
        assert_eq!(saved.custom, Some(legacy.clone()));
        assert!(saved.migration_warning.as_deref().is_some_and(|text| text.contains("尚未保存")));
        let rows: i64 = db
            .query_row("SELECT COUNT(*) FROM app_settings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0, "persist=false 不得写入");

        db.execute_batch(
            "CREATE TRIGGER deny_insert BEFORE INSERT ON app_settings \
             BEGIN SELECT RAISE(ABORT, 'denied'); END;",
        )
        .unwrap();
        let saved = super::settings_from_db(&db, || Ok(Some(legacy_text.clone())), true).unwrap();
        assert_eq!(saved.custom, Some(legacy.clone()));
        assert!(
            saved
                .migration_warning
                .as_deref()
                .is_some_and(|warning| warning.contains("尚未保存"))
        );
        db.execute_batch("DROP TRIGGER deny_insert").unwrap();

        let saved = super::settings_from_db(&db, || Ok(Some(legacy_text.clone())), true).unwrap();
        assert_eq!(saved.migration_warning, None);
        // 已迁移后不再读取旧文本：闭包被调用即测试失败。
        let saved = super::settings_from_db(&db, || panic!("已配置时不得读取旧文本"), true).unwrap();
        assert_eq!(saved.custom, Some(legacy));

        db.execute(
            "INSERT INTO app_settings(key,value) VALUES('xberg_source','bogus')",
            [],
        )
        .unwrap();
        assert!(super::settings_from_db(&db, || Ok(None), true).is_err());
        db.execute(
            "UPDATE app_settings SET value='downloaded' WHERE key='xberg_source'",
            [],
        )
        .unwrap();
        let downloaded = root.path().join("downloaded-runtime");
        db.execute(
            "INSERT INTO app_settings(key,value) VALUES('xberg_downloaded_directory',?1)",
            [downloaded.to_string_lossy().into_owned()],
        )
        .unwrap();
        let saved = super::settings_from_db(&db, || Ok(Some("C:/legacy".to_string())), true).unwrap();
        assert_eq!(saved.source, super::Source::Downloaded);
        assert_eq!(saved.downloaded, Some(downloaded));
        assert_eq!(saved.custom, None, "旧目录只在来源为 custom 时填充");
    }

    #[test]
    fn save_directory_select_and_preserve_valid_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let _guard = IsolatedState::new(&state);
        assert_eq!(crate::app_paths::state_dir().unwrap(), state);
        assert_eq!(crate::app_paths::state_dir_unlogged().unwrap(), state);

        let custom_runtime = runtime_dir(temp.path(), "custom-runtime");
        let downloaded_runtime = runtime_dir(temp.path(), "downloaded-runtime");
        let custom_canonical = std::fs::canonicalize(&custom_runtime).unwrap();
        let downloaded_canonical = std::fs::canonicalize(&downloaded_runtime).unwrap();

        assert!(super::save_directory(super::Source::Custom, std::path::Path::new("relative"), false).is_err());
        let empty_dir = temp.path().join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        assert!(super::save_directory(super::Source::Custom, &empty_dir, false).is_err());
        assert!(super::save_directory(
            super::Source::Custom,
            &custom_runtime.join("xberg.exe"),
            false
        )
        .is_err());

        assert_eq!(
            super::save_directory(super::Source::Custom, &custom_runtime, false).unwrap(),
            custom_canonical
        );
        let saved = super::settings().unwrap();
        assert_eq!(saved.source, super::Source::Custom);
        assert_eq!(saved.directory(), Some(custom_canonical.as_path()));

        super::save_directory(super::Source::Downloaded, &downloaded_runtime, false).unwrap();
        let saved = super::settings().unwrap();
        assert_eq!(saved.source, super::Source::Downloaded);
        assert_eq!(saved.downloaded, Some(downloaded_canonical.clone()));
        assert_eq!(saved.custom, Some(custom_canonical.clone()));

        super::select(super::Source::Custom).unwrap();
        assert_eq!(super::settings().unwrap().source, super::Source::Custom);
        assert!(super::select(super::Source::Bundled).is_err());
        super::select(super::Source::Downloaded).unwrap();
        assert_eq!(super::required().unwrap(), downloaded_canonical);
        super::select(super::Source::Custom).unwrap();
        std::fs::remove_file(downloaded_runtime.join("xberg.exe")).unwrap();
        assert!(super::select(super::Source::Downloaded).is_err());
        assert_eq!(super::required().unwrap(), custom_canonical);
        std::fs::write(downloaded_runtime.join("xberg.exe"), b"fixture").unwrap();

        super::save_bundled_directory(&downloaded_runtime).unwrap();
        assert_eq!(
            super::save_directory(super::Source::Custom, &custom_runtime, true).unwrap(),
            downloaded_canonical,
            "preserve_valid 时保留已生效的随包来源"
        );
        assert_eq!(super::settings().unwrap().source, super::Source::Bundled);

        let db = super::open(&state).unwrap();
        assert_eq!(
            super::active_directory_in_transaction(&db).unwrap(),
            Some(downloaded_canonical)
        );
        db.execute(
            "UPDATE app_settings SET value='bogus' WHERE key='xberg_source'",
            [],
        )
        .unwrap();
        assert!(super::active_directory_in_transaction(&db).is_err());
    }

    #[test]
    fn save_directory_migrates_legacy_text_for_non_custom_sources() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let _guard = IsolatedState::new(&state);
        let legacy = temp.path().join("legacy-runtime");
        write_legacy(&state, &format!("  {}\n", legacy.display()));
        let bundled_runtime = runtime_dir(temp.path(), "bundled-runtime");
        super::save_bundled_directory(&bundled_runtime).unwrap();
        let saved = super::settings().unwrap();
        assert_eq!(saved.source, super::Source::Bundled);
        assert_eq!(saved.custom, Some(legacy));
        assert_eq!(
            saved.bundled,
            Some(std::fs::canonicalize(&bundled_runtime).unwrap())
        );
    }

    #[test]
    fn effective_directory_and_required_follow_bundled_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let _guard = IsolatedState::new(&state);
        assert_eq!(super::effective_directory().unwrap(), None);
        assert!(super::required().is_err());
        assert_eq!(super::bundled_directory().unwrap(), None);

        let bundled_runtime = runtime_dir(temp.path(), "bundled-runtime");
        std::env::set_var("JCHTOOLS_TEST_BUNDLED_XBERG_DIR", &bundled_runtime);
        assert_eq!(
            super::bundled_directory().unwrap(),
            Some(bundled_runtime.clone())
        );
        let (directory, warning) = super::effective_directory_with_warning().unwrap();
        let canonical = std::fs::canonicalize(&bundled_runtime).unwrap();
        assert_eq!(directory, Some(canonical.clone()));
        assert_eq!(warning, None);
        assert!(!state.exists(), "只读命令路径不得创建或迁移配置");
        assert_eq!(super::required().unwrap(), canonical);
        super::initialize().unwrap();
        assert_eq!(super::settings().unwrap().source, super::Source::Bundled);

        let invalid = temp.path().join("invalid-runtime");
        std::fs::create_dir_all(&invalid).unwrap();
        std::env::set_var("JCHTOOLS_TEST_BUNDLED_XBERG_DIR", &invalid);
        assert_eq!(super::bundled_directory().unwrap(), None);
    }

    #[test]
    fn read_only_fallback_leaves_invalid_saved_directory_and_legacy_db_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let _guard = IsolatedState::new(&state);
        let bundled = runtime_dir(temp.path(), "package");
        std::env::set_var("JCHTOOLS_TEST_BUNDLED_XBERG_DIR", &bundled);
        let db = rusqlite::Connection::open(state.join("config.sqlite3")).unwrap();
        db.execute_batch(super::APP_SETTINGS_SCHEMA).unwrap();
        db.execute_batch("INSERT INTO app_settings VALUES('xberg_directory','relative/invalid');").unwrap();
        let (directory, warning) = super::effective_directory_with_warning().unwrap();
        assert_eq!(directory, Some(bundled.canonicalize().unwrap()));
        assert!(warning.as_deref().is_some_and(|text| text.contains("未改写")));
        assert!(!state.join("config").exists());
        super::initialize().unwrap();
        let configured = super::settings().unwrap();
        assert_eq!(configured.source, super::Source::Custom);
        assert_eq!(configured.directory(), Some(std::path::Path::new("relative/invalid")));
        assert_eq!(db.query_row(
            "SELECT value FROM app_settings WHERE key='xberg_directory'", [], |row| row.get::<_, String>(0)
        ).unwrap(), "relative/invalid");
    }

    #[test]
    fn store_open_and_legacy_file_helpers_report_failures() {
        let temp = tempfile::tempdir().unwrap();
        let file_root = temp.path().join("root-file");
        std::fs::write(&file_root, b"x").unwrap();
        assert!(super::open(&file_root).is_err());

        let blocked = temp.path().join("blocked");
        std::fs::create_dir_all(blocked.join("config.sqlite3")).unwrap();
        assert!(super::open(&blocked).is_err());

        let missing = temp.path().join("missing.txt");
        assert_eq!(
            super::store::read_legacy_file(&missing).unwrap(),
            None
        );
        let present = temp.path().join("present.txt");
        std::fs::write(&present, "contents").unwrap();
        assert_eq!(
            super::store::read_legacy_file(&present).unwrap(),
            Some("contents".to_string())
        );
        assert!(super::store::read_legacy_file(temp.path()).is_err());

        assert!(super::store::legacy_directory_value("  ").is_err());
        assert!(super::store::legacy_directory_value("relative/path").is_err());
        let absolute = temp.path().join("runtime");
        assert_eq!(
            super::store::legacy_directory_value(&format!(" {} ", absolute.display())),
            Ok(absolute.to_string_lossy().as_ref())
        );

        let db = super::open(temp.path()).unwrap();
        let value = absolute.to_string_lossy().into_owned();
        assert!(super::store::write_legacy_directory(&db, &value));
        assert!(super::store::write_legacy_directory(&db, &value));
        db.execute_batch(
            "CREATE TRIGGER deny_insert BEFORE INSERT ON app_settings \
             BEGIN SELECT RAISE(ABORT, 'denied'); END;",
        )
        .unwrap();
        let other = temp.path().join("other").to_string_lossy().into_owned();
        assert!(!super::store::write_legacy_directory(&db, &other));
    }

    #[test]
    fn failed_source_switch_rolls_back_new_path_and_keeps_effective_directory() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let _isolation = IsolatedState::new(&state);
        assert_eq!(super::load().unwrap(), None);
        let custom = runtime_dir(temp.path(), "old");
        let bundled = runtime_dir(temp.path(), "new");
        super::save(&custom).unwrap();
        let previous = custom.canonicalize().unwrap();
        assert_eq!(super::load().unwrap().as_ref(), Some(&previous));
        let db = super::open(&state).unwrap();
        db.execute_batch(
            "CREATE TRIGGER deny_switch BEFORE INSERT ON app_settings
             WHEN NEW.key='xberg_source' AND NEW.value='bundled'
             BEGIN SELECT RAISE(ABORT, 'source denied'); END;",
        ).unwrap();
        let error = super::save_bundled_directory(&bundled).unwrap_err();
        assert!(error.contains("source denied"), "{error}");
        let saved = super::settings().unwrap();
        assert_eq!(saved.directory(), Some(previous.as_path()));
        assert_eq!(saved.bundled, None, "失败事务不得保存前一条目录变更");
        assert_eq!(super::load().unwrap(), Some(previous));
    }

    #[test]
    fn failed_legacy_preservation_leaves_original_user_path_and_does_not_switch_source() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let _isolation = IsolatedState::new(&state);
        let custom = runtime_dir(temp.path(), "legacy");
        let bundled = runtime_dir(temp.path(), "bundled");
        let db = super::open(&state).unwrap();
        let legacy_text = custom.to_str().unwrap();
        db.execute_batch(
            "CREATE TRIGGER deny_preservation BEFORE INSERT ON app_settings
             WHEN NEW.key='xberg_custom_directory'
             BEGIN SELECT RAISE(ABORT, 'cannot preserve user path'); END;",
        ).unwrap();

        // First exercise the old text-file migration.
        write_legacy(&state, legacy_text);
        let error = super::save_bundled_directory(&bundled).unwrap_err();
        assert!(error.contains("迁移旧 Xberg 用户目录失败") && error.contains("cannot preserve user path"), "{error}");
        let saved = super::settings().unwrap();
        assert_eq!(saved.source, super::Source::Custom);
        assert_eq!(saved.custom.as_deref(), Some(custom.as_path()));
        assert_eq!(saved.bundled, None);

        // settings() persisted the original as the legacy SQLite value. A subsequent
        // switch must not discard that value if promoting it to a source fails.
        let error = super::save_bundled_directory(&bundled).unwrap_err();
        assert!(error.contains("cannot preserve user path"), "{error}");
        assert_eq!(super::load().unwrap().as_deref(), Some(custom.as_path()));
        let saved = super::settings().unwrap();
        assert_eq!(saved.source, super::Source::Custom);
        assert_eq!(saved.custom.as_deref(), Some(custom.as_path()));
        assert_eq!(saved.bundled, None);
    }

    #[test]
    fn malformed_source_cannot_be_overwritten_by_automatic_bundle_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let _isolation = IsolatedState::new(&state);
        let runtime = runtime_dir(temp.path(), "runtime");
        let db = super::open(&state).unwrap();
        db.execute(
            "INSERT INTO app_settings(key, value) VALUES ('xberg_source', x'ff')",
            [],
        ).unwrap();
        let error = super::save_directory(super::Source::Bundled, &runtime, true).unwrap_err();
        assert!(error.contains("读取 Xberg 当前来源失败"), "{error}");
        let stored: String = db.query_row(
            "SELECT hex(value) FROM app_settings WHERE key='xberg_source'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(stored, "FF");
        assert_eq!(super::load().unwrap(), None);
    }

    #[test]
    fn malformed_storage_and_nested_read_transactions_do_not_choose_a_default_source() {
        let temp = tempfile::tempdir().unwrap();
        let db = super::open(temp.path()).unwrap();
        db.execute_batch("BEGIN").unwrap();
        let error = super::settings_from_db(&db, || Ok(None), true).unwrap_err();
        assert!(error.contains("开始读取 Xberg 来源"), "{error}");
        db.execute_batch("ROLLBACK").unwrap();
        db.execute_batch("INSERT INTO app_settings(key,value) VALUES ('xberg_source', x'0102'), ('xberg_directory', x'0304');").unwrap();
        assert!(super::settings_from_db(&db, || Ok(None), true).is_err_and(|error| error.contains("读取 Xberg 配置失败")));
        assert!(super::load_from_db(temp.path(), &db).is_err_and(|error| error.contains("读取 Xberg 配置失败")));

        drop(db);
        std::fs::write(super::config_path(temp.path()).unwrap(), b"invalid database file with a broken header").unwrap();
        assert!(super::open(temp.path()).is_err_and(|error| error.contains("初始化应用配置 SQLite 失败")));
    }

    #[test]
    fn legacy_path_remains_usable_when_migration_cannot_write() {
        let temp = tempfile::tempdir().unwrap();
        let _isolation = IsolatedState::new(temp.path());
        let legacy = runtime_dir(temp.path(), "legacy");
        write_legacy(temp.path(), &legacy.display().to_string());
        let db = super::open(temp.path()).unwrap();
        db.execute_batch(
            "CREATE TRIGGER deny_migration BEFORE INSERT ON app_settings
             BEGIN SELECT RAISE(ABORT, 'read only'); END;",
        ).unwrap();

        assert_eq!(super::load().unwrap(), Some(legacy.clone()));
        let (effective, warning) = super::effective_directory_with_warning().unwrap();
        assert_eq!(effective, Some(legacy));
        assert!(warning.is_some_and(|text| text.contains("尚未保存")));
        let count: i64 = db.query_row("SELECT count(*) FROM app_settings", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn directory_override_strategies_cover_asset_roots() {
        assert_eq!(test_directory_override(true, |_| None), Ok(None));
        let asset_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
        assert_eq!(
            test_directory_override(true, |key| {
                (key == "JCHTOOLS_MARKDOWN_TEST_ASSET_ROOT")
                    .then(|| asset_root.clone().into_os_string())
            }),
            Ok(Some(asset_root.join("app-settings")))
        );
        assert!(test_directory_override(true, |key| {
            (key == "JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT").then(|| OsString::from("relative-assets"))
        })
        .is_err());
        assert_eq!(
            super::test_bundle_override(true, |_| None),
            Ok(super::BundleOverride::Unchanged)
        );
    }

    #[test]
    fn valid_runtime_directory_checks_members() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(
            super::discovery::valid_runtime_directory(std::path::Path::new("relative")).unwrap(),
            false
        );
        let missing = temp.path().join("missing");
        assert_eq!(
            super::discovery::valid_runtime_directory(&missing).unwrap(),
            false
        );
        let directory = temp.path().join("runtime");
        std::fs::create_dir_all(&directory).unwrap();
        assert_eq!(
            super::discovery::valid_runtime_directory(&directory).unwrap(),
            false
        );
        std::fs::create_dir_all(directory.join("xberg.exe")).unwrap();
        assert_eq!(
            super::discovery::valid_runtime_directory(&directory).unwrap(),
            false,
            "xberg.exe 必须是文件"
        );
        std::fs::remove_dir(directory.join("xberg.exe")).unwrap();
        std::fs::write(directory.join("xberg.exe"), b"x").unwrap();
        assert!(super::discovery::valid_runtime_directory(&directory).unwrap());
    }

    #[test]
    fn application_directory_resolves_current_executable_parent() {
        let expected = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap();
        assert_eq!(crate::app_paths::application_directory().unwrap(), expected);
    }
}
