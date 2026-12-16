//! P-04：仅持久化外观，不从任务快照恢复处理规则。
use super::{apply_theme, system_dark, xberg_settings, AppWindow, State};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use slint::ComponentHandle;
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

// 首帧只读已有偏好，不建库、不迁移，也不等待其他进程释放写锁。
fn load(root: &std::path::Path) -> anyhow::Result<Option<String>> {
    let path = root.join("config.sqlite3");
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::ZERO)?;
    Ok(db
        .query_row(
            "SELECT value FROM app_settings WHERE key='theme'",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<State>>, root: Result<PathBuf, String>) {
    if let Ok(path) = &root {
        match load(path) {
            Ok(Some(value)) if matches!(value.as_str(), "light" | "dark" | "system") => {
                if value == "system" {
                    ui.set_system_dark(system_dark());
                }
                state.borrow_mut().config.theme = value;
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "无法读取主题，使用默认浅色"),
        }
    }
    apply_theme(ui, &state.borrow());
    let weak = ui.as_weak();
    let state = state.clone();
    ui.on_select_theme(move |choice| {
        let Some(ui) = weak.upgrade() else { return };
        let value = match choice {
            1 => "light",
            2 => "dark",
            _ => {
                ui.set_system_dark(system_dark());
                "system"
            }
        };
        value.clone_into(&mut state.borrow_mut().config.theme);
        apply_theme(&ui, &state.borrow());
        let result = root
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|path| xberg_settings::open_with_timeout(path, Duration::ZERO))
            .and_then(|db| {
                db.execute(
                    "INSERT INTO app_settings(key,value) VALUES('theme',?1) \
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    [value],
                )
                .map_err(|error| error.to_string())
            });
        const SAVE_FAILURE: &str = "主题已切换，但未能保存，请重新选择：";
        if let Err(error) = result {
            tracing::warn!(%error, "主题偏好保存失败");
            ui.set_error_text(format!("{SAVE_FAILURE}{error}").into());
        } else if ui.get_error_text().starts_with(SAVE_FAILURE) {
            ui.set_error_text("".into());
        }
    });
}
