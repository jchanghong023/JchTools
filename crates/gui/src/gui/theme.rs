//! P-04：仅持久化外观，不从任务快照恢复处理规则。
use super::{apply_theme, system_dark, ui_pump::PumpView, xberg_settings, AppWindow, State};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use slint::ComponentHandle;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::mpsc,
    time::Duration,
};

// 首帧只读已有偏好，不建库、不迁移，也不等待其他进程释放写锁。
pub(super) fn load(root: &std::path::Path) -> anyhow::Result<Option<String>> {
    load_with_timeout(root, Duration::ZERO)
}

fn load_with_timeout(
    root: &std::path::Path,
    timeout: Duration,
) -> anyhow::Result<Option<String>> {
    let path = xberg_settings::config_path(root).map_err(anyhow::Error::msg)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(timeout)?;
    Ok(db
        .query_row(
            "SELECT value FROM app_settings WHERE key='theme'",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

enum Action {
    Restore,
    Save(&'static str),
}

struct Reply {
    revision: u64,
    action: Action,
    result: Result<Option<String>, String>,
}

struct Worker {
    requests: mpsc::Sender<(u64, Action)>,
    replies: mpsc::Receiver<Reply>,
    thread: std::thread::JoinHandle<()>,
}

pub(super) struct ThemeSession {
    root: Result<PathBuf, String>,
    retry_restore: bool,
    revision: Cell<u64>,
    pending: Cell<usize>,
    worker: RefCell<Option<Worker>>,
    window: slint::Weak<AppWindow>,
    state: Rc<RefCell<State>>,
}

impl ThemeSession {
    pub(super) fn first_frame(self: &Rc<Self>) {
        if self.retry_restore && self.revision.get() == 0 {
            self.submit(Action::Restore);
        }
    }

    fn submit(self: &Rc<Self>, action: Action) {
        let revision = self.revision.get();
        let queued = (|| {
            let mut worker = self.worker.borrow_mut();
            let worker = match &mut *worker {
                Some(worker) => worker,
                empty => empty.insert(start_worker(self.root.clone())?),
            };
            worker.requests.send((revision, action)).map_err(|error| error.to_string())
        })();
        match queued {
            Ok(()) => {
                let pending = self.pending.get();
                self.pending.set(pending + 1);
                if pending == 0 {
                    self.schedule_reply();
                }
            }
            Err(error) => {
                if let Some(ui) = self.window.upgrade() {
                    feedback(&ui, Err(error));
                }
            }
        }
    }

    fn schedule_reply(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        slint::Timer::single_shot(Duration::from_millis(20), move || {
            let Some(session) = weak.upgrade() else { return };
            let Some(ui) = session.window.upgrade() else { return };
            if let Some(worker) = session.worker.borrow().as_ref() {
                for reply in worker.replies.try_iter() {
                    session.pending.set(session.pending.get() - 1);
                    if reply.revision != session.revision.get() {
                        continue;
                    }
                    match reply.action {
                        Action::Restore => {
                            if let Ok(value) = reply.result {
                                complete_restore(&ui, &session.state, session.revision.get(), value, system_dark);
                            }
                        }
                        Action::Save(_) => feedback(&ui, reply.result.map(drop)),
                    }
                }
                if session.pending.get() != 0 {
                    session.schedule_reply();
                }
            };
        });
    }

    pub(super) fn finish(&self) {
        if let Some(Worker { requests, thread, .. }) = self.worker.borrow_mut().take() {
            drop(requests);
            let _ = thread.join();
        }
    }
}

fn start_worker(root: Result<PathBuf, String>) -> Result<Worker, String> {
    let (requests, tasks) = mpsc::channel();
    let (output, replies) = mpsc::channel();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let thread = std::thread::Builder::new().name("theme-preferences".into()).spawn(move || {
        tracing::dispatcher::with_default(&dispatch, || {
            for (revision, action) in tasks {
                let result = match action {
                    Action::Restore => retry_load(&root),
                    Action::Save(value) => save(&root, value).map(|()| None),
                };
                let _ = output.send(Reply { revision, action, result });
            }
        });
    }).map_err(|error| error.to_string())?;
    Ok(Worker { requests, replies, thread })
}

pub(super) fn wire(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    root: Result<PathBuf, String>,
) -> Rc<ThemeSession> {
    let retry_restore = restore(ui, state, &root, system_dark);
    let session = Rc::new(ThemeSession {
        root,
        retry_restore,
        revision: Cell::new(0),
        pending: Cell::new(0),
        worker: RefCell::new(None),
        window: ui.as_weak(),
        state: state.clone(),
    });
    let weak = Rc::downgrade(&session);
    ui.on_select_theme(move |choice| {
        let Some(session) = weak.upgrade() else { return };
        if let Some(ui) = session.window.upgrade() {
            let value = select(&ui, &session.state, choice, system_dark);
            session.revision.set(session.revision.get().wrapping_add(1));
            session.submit(Action::Save(value));
        }
    });
    session
}

fn restore(
    ui: &impl PumpView,
    state: &RefCell<State>,
    root: &Result<PathBuf, String>,
    system_dark: impl FnOnce() -> bool,
) -> bool {
    let retry = match root.as_ref().ok().map(|path| load(path)) {
        Some(Ok(value)) => {
            complete_restore(ui, state, 0, value, system_dark);
            return false;
        }
        Some(Err(error)) => {
            let busy = matches!(
                error.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(reason, _))
                    if matches!(reason.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            );
            tracing::warn!(retry = busy, reason = %jchtools_foundation::logging::safe_error(&error.to_string()), "首屏未能读取外观");
            busy
        }
        None => false,
    };
    apply_theme(ui, &state.borrow());
    retry
}

fn complete_restore(
    ui: &impl PumpView,
    state: &RefCell<State>,
    revision: u64,
    value: Option<String>,
    system_dark: impl FnOnce() -> bool,
) {
    if revision != 0 {
        return;
    }
    if let Some(value) = value.filter(|value| matches!(value.as_str(), "light" | "dark" | "system")) {
        if value == "system" {
            ui.set_system_dark(system_dark());
        }
        state.borrow_mut().config.theme = value;
    }
    apply_theme(ui, &state.borrow());
}

fn retry_load(root: &Result<PathBuf, String>) -> Result<Option<String>, String> {
    let result = root.as_ref().map_err(Clone::clone).and_then(|root| {
        load_with_timeout(root, Duration::from_secs(2)).map_err(|error| error.to_string())
    });
    match &result {
        Ok(value) => tracing::info!(event = "theme_restore_completed", choice = ?value.as_deref().filter(|choice| matches!(*choice, "light" | "dark" | "system"))),
        Err(reason) => tracing::warn!(event = "theme_restore_failed", reason = %jchtools_foundation::logging::safe_error(reason)),
    }
    result
}

fn select(
    ui: &impl PumpView,
    state: &RefCell<State>,
    choice: i32,
    system_dark: impl FnOnce() -> bool,
) -> &'static str {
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
    value
}

fn save(root: &Result<PathBuf, String>, value: &'static str) -> Result<(), String> {
    let result = root
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|path| xberg_settings::open_with_timeout(path, Duration::from_secs(2)))
        .and_then(|db| {
            db.execute(
                "INSERT INTO app_settings(key,value) VALUES('theme',?1) \
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [value],
            )
            .map(drop)
            .map_err(|error| error.to_string())
        });
    match &result {
        Ok(()) => tracing::info!(event = "theme_save_completed", choice = value, "主题偏好已保存"),
        Err(reason) => tracing::warn!(event = "theme_save_failed", choice = value, reason = %jchtools_foundation::logging::safe_error(reason), "主题偏好保存失败"),
    }
    result
}

fn feedback(ui: &impl PumpView, result: Result<(), String>) {
    const SAVE_FAILURE: &str = "主题已切换，但未能保存，请重新选择：";
    if let Err(error) = result {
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
        let session = wire(&model, &state, Ok(tmp.path().to_owned()));
        assert_eq!(model.get_theme(), 2);
        model.invoke_select_theme(1);
        assert_eq!(state.borrow().config.theme, "light");
        session.finish();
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
            let value = select(&ui, &state, choice, || false);
            feedback(&ui, save(&root, value));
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
        let value = select(&ui, &state, 2, || false);
        feedback(&ui, save(&Err("目录不可用".into()), value));
        assert_eq!(*ui.theme.borrow(), 2);
        assert!(ui.get_error_text().contains("目录不可用"));
        feedback(&ui, save(&Ok(tmp.path().to_owned()), value));
        assert!(ui.get_error_text().is_empty());
        assert_eq!(load(tmp.path()).unwrap().as_deref(), Some("dark"));
    }

    #[test]
    fn exclusive_write_delays_preference_without_overwriting_a_new_choice() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Ok(tmp.path().to_owned());
        save(&root, "dark").unwrap();
        let db = xberg_settings::open_with_timeout(tmp.path(), Duration::ZERO).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE").unwrap();
        let state = RefCell::new(initial_state());
        let view = MemoryView::default();
        assert!(restore(&view, &state, &root, || false));
        assert_eq!(*view.theme.borrow(), 1);
        db.execute_batch("COMMIT").unwrap();
        let restored = retry_load(&root).unwrap();
        let fresh = MemoryView::default();
        complete_restore(&fresh, &state, 0, restored.clone(), || false);
        assert_eq!(*fresh.theme.borrow(), 2);
        select(&view, &state, 0, || true);
        complete_restore(&view, &state, 1, restored, || false);
        assert_eq!(*view.theme.borrow(), 0);
        assert!(*view.system_dark.borrow());
    }

    #[test]
    fn queued_theme_changes_finish_in_order_even_after_the_loop_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Rc::new(RefCell::new(initial_state()));
        let model = crate::gui::model_fixture::model();
        let session = wire(&model, &state, Ok(tmp.path().to_owned()));
        for choice in [2, 0, 1] {
            model.invoke_select_theme(choice);
        }
        assert_eq!(model.get_theme(), 1);
        session.finish();
        assert_eq!(load(tmp.path()).unwrap().as_deref(), Some("light"));
    }
}
