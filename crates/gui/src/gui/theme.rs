//! P-04：仅持久化外观，不从任务快照恢复处理规则。
use super::{apply_theme, system_dark, ui_pump::PumpView, xberg_settings, AppWindow, State};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use slint::ComponentHandle;
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

// 首帧只读已有偏好，不建库、不迁移，也不等待其他进程释放写锁。
pub(super) fn load(root: &std::path::Path) -> anyhow::Result<Option<String>> {
    let path = xberg_settings::config_path(root).map_err(anyhow::Error::msg)?;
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
    restore(ui, state, &root, system_dark);
    let weak = ui.as_weak();
    let state = state.clone();
    ui.on_select_theme(move |choice| {
        if let Some(ui) = weak.upgrade() {
            select(&ui, &state, &root, choice, system_dark);
        }
    });
}

fn restore(
    ui: &impl PumpView,
    state: &RefCell<State>,
    root: &Result<PathBuf, String>,
    system_dark: impl FnOnce() -> bool,
) {
    if let Ok(path) = root {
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
}

fn select(
    ui: &impl PumpView,
    state: &RefCell<State>,
    root: &Result<PathBuf, String>,
    choice: i32,
    system_dark: impl FnOnce() -> bool,
) {
    let value = match choice {
        1 => "light",
        2 => "dark",
        _ => {
            ui.set_system_dark(system_dark());
            "system"
        }
    };
    value.clone_into(&mut state.borrow_mut().config.theme);
    apply_theme(ui, &state.borrow());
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::{run::initial_state, ui_pump::MemoryView};

    #[test]
    fn invalid_persisted_preference_does_not_override_the_current_theme() {
        let tmp = tempfile::tempdir().unwrap();
        let db = xberg_settings::open_with_timeout(tmp.path(), Duration::ZERO).unwrap();
        db.execute(
            "INSERT OR REPLACE INTO app_settings(key,value) VALUES('theme','unknown')",
            [],
        )
        .unwrap();
        drop(db);
        let state = Rc::new(RefCell::new(initial_state()));
        state.borrow_mut().config.theme = "dark".into();
        let model = crate::gui::model_fixture::model();
        wire(&model, &state, Ok(tmp.path().to_owned()));
        assert_eq!(model.get_theme(), 2);
        model.invoke_select_theme(1);
        assert_eq!(state.borrow().config.theme, "light");
        assert_eq!(load(tmp.path()).unwrap().as_deref(), Some("light"));
    }

    #[test]
    fn saved_theme_survives_restart_and_system_choice_tracks_current_appearance() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Ok(tmp.path().to_owned());
        let state = RefCell::new(initial_state());
        let ui = MemoryView::default();
        ui.set_error_text("任务加载失败".into());
        for choice in [2, 1, 0] {
            select(&ui, &state, &root, choice, || false);
            assert_eq!(ui.get_error_text().as_str(), "任务加载失败");
            let next = MemoryView::default();
            let fresh = RefCell::new(initial_state());
            restore(&next, &fresh, &root, || true);
            assert_eq!(*next.theme.borrow(), choice);
            assert_eq!(*next.system_dark.borrow(), choice == 0);
        }
    }

    #[test]
    fn failed_save_keeps_session_choice_and_retry_clears_only_theme_error() {
        let tmp = tempfile::tempdir().unwrap();
        let state = RefCell::new(initial_state());
        let ui = MemoryView::default();
        select(&ui, &state, &Err("目录不可用".into()), 2, || false);
        assert_eq!(*ui.theme.borrow(), 2);
        assert!(ui.get_error_text().contains("目录不可用"));
        select(&ui, &state, &Ok(tmp.path().to_owned()), 2, || false);
        assert!(ui.get_error_text().is_empty());
        assert_eq!(load(tmp.path()).unwrap().as_deref(), Some("dark"));
    }
}
