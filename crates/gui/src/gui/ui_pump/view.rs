//! 事件泵的界面与后台入口。只依赖读写属性，不创建测试窗口。
use super::super::{
    apply_codeagent_messages, apply_plan_readiness, ensure_snap_supervisor,
    launch_markdown_conversion, load_plan_state, markdown, request_fail_page, settings,
    start_markdown_readiness, wake_event_loop, AppWindow, Arc, ComponentHandle, EventSender, FailRow,
    Instant, ModelRc, PageKey, PathBuf, PlanLoadSync, PlanQuery, PlanRow, PlanSnapshot, Rc, RefCell,
    RuleRow, SharedString, State, ToolRow,
};
use super::super::{
    codeagent::set_codeagent_observing, ui_pump_events_plan::recompute_plan_async,
    ui_state::spawn_idle_directory_probe,
};
use jchtools_ui::SnapPreferenceSave;

// 同一份属性声明生成 Slint 转发与内存替身；业务方法不接触窗口生命周期。
macro_rules! pump_properties {
    ($($field:ident: ($ty:ty) $get:tt $set:tt;)*) => {
        pub(in crate::gui) trait PumpView {
            $(pump_properties!(@decl get $get $ty); pump_properties!(@decl set $set $ty);)*
            fn wake(&self);
            fn quit(&self);
            fn stopping(&self) -> bool;
            fn managed_close(&self) -> bool;
            fn meeting_pending(&self) -> bool;
            fn meeting_saving(&self) -> bool;
            fn model_trial_stopping(&self) -> Option<bool>;
            fn accounts_reading(&self) -> bool;
            fn accounts_saving(&self) -> bool;
            fn sharing_operation(&self) -> bool;
            fn scheduled_operation(&self) -> bool;
            fn welink_operation(&self) -> bool;
            fn red_clipboard_operation(&self) -> bool;
            fn file_server_saving(&self) -> bool;
            fn credential_page_visible(&self) -> bool;
            fn pump_codeagent(&self, state: &Rc<RefCell<State>>);
            fn observe_codeagent(&self, state: &Rc<RefCell<State>>, observing: bool);
            fn sharing_due(&self, state: &State) -> Option<Instant>;
            fn check_markdown(&self, state: &Rc<RefCell<State>>, out: &EventSender);
            fn launch_markdown(&self, state: &Rc<RefCell<State>>, out: &EventSender, options: markdown::Options);
            fn ensure_snap(&self, state: &Rc<RefCell<State>>);
            fn request_fail_page(&self, state: &Rc<RefCell<State>>, page: usize);
            fn restore_settings(&self, state: &Rc<RefCell<State>>, out: &EventSender);
            fn migration_finished(&self, state: &Rc<RefCell<State>>);
            fn apply_plan_readiness(&self, state: &State, snapshot: Option<&PlanSnapshot>);
            fn load_plan(&self, out: &EventSender, sync: &Arc<PlanLoadSync>, path: PathBuf, directory: String, query: PlanQuery);
            fn recompute_plan(&self, out: EventSender, path: PathBuf);
            fn probe_directory(&self, state: &State);
        }

        impl PumpView for AppWindow {
            $(pump_properties!(@window get $get $ty); pump_properties!(@window set $set $ty);)*
            fn wake(&self) { wake_event_loop(); }
            fn quit(&self) { let _ = slint::quit_event_loop(); }
            fn stopping(&self) -> bool {
                #[cfg(windows)]
                { super::super::app_exit::stopping() }
                #[cfg(not(windows))]
                { super::super::exit_stopping() }
            }
            fn managed_close(&self) -> bool {
                #[cfg(windows)]
                { super::super::app_exit::has_window_coordinator() }
                #[cfg(not(windows))]
                { false }
            }
            fn meeting_pending(&self) -> bool { self.global::<jchtools_ui::Meeting<'_>>().get_pending() }
            fn meeting_saving(&self) -> bool { self.global::<jchtools_ui::Meeting<'_>>().get_saving() }
            fn model_trial_stopping(&self) -> Option<bool> {
                let sharing = self.global::<jchtools_ui::CodeAgentSharing<'_>>();
                sharing.get_trial_active().then(|| sharing.get_trial_stopping())
            }
            fn accounts_reading(&self) -> bool { self.global::<jchtools_ui::CodeAgentSharing<'_>>().get_accounts_busy() }
            fn accounts_saving(&self) -> bool { self.global::<jchtools_ui::CodeAgentSharing<'_>>().get_accounts_saving() }
            fn sharing_operation(&self) -> bool {
                let sharing = self.global::<jchtools_ui::CodeAgentSharing<'_>>();
                sharing.get_busy() || sharing.get_center_test_busy() || sharing.get_local_test_busy()
            }
            fn scheduled_operation(&self) -> bool { self.get_scheduled_pending() || self.get_exceed_busy() }
            fn welink_operation(&self) -> bool { !self.get_welink_operation().is_empty() }
            fn red_clipboard_operation(&self) -> bool { !self.get_red_clipboard_operation().is_empty() }
            fn file_server_saving(&self) -> bool {
                #[cfg(windows)]
                { self.get_file_server_view().pending }
                #[cfg(not(windows))]
                { false }
            }
            fn credential_page_visible(&self) -> bool {
                self.get_active_page() == PageKey::CodeAgent
                    && self.global::<jchtools_ui::CodeAgentSharing<'_>>().get_tab() == 4
                    && !self.window().is_minimized()
            }
            fn pump_codeagent(&self, state: &Rc<RefCell<State>>) {
                apply_codeagent_messages(self, state);
                state.borrow_mut().codeagent_sharing.pump(self);
            }
            fn observe_codeagent(&self, state: &Rc<RefCell<State>>, observing: bool) {
                set_codeagent_observing(state, observing);
            }
            fn sharing_due(&self, state: &State) -> Option<Instant> {
                state.codeagent_sharing.next_poll(self)
            }
            fn check_markdown(&self, state: &Rc<RefCell<State>>, out: &EventSender) {
                start_markdown_readiness(self, state, out);
            }
            fn launch_markdown(&self, state: &Rc<RefCell<State>>, out: &EventSender, options: markdown::Options) {
                launch_markdown_conversion(self, state, out, options);
            }
            fn ensure_snap(&self, state: &Rc<RefCell<State>>) { ensure_snap_supervisor(state); }
            fn request_fail_page(&self, state: &Rc<RefCell<State>>, page: usize) { request_fail_page(state, page); }
            fn restore_settings(&self, state: &Rc<RefCell<State>>, out: &EventSender) {
                settings::restore_finished(self, state, out);
            }
            fn migration_finished(&self, state: &Rc<RefCell<State>>) { settings::startup_migration_finished(state); }
            fn apply_plan_readiness(&self, state: &State, snapshot: Option<&PlanSnapshot>) {
                apply_plan_readiness(self, state, snapshot);
            }
            fn load_plan(&self, out: &EventSender, sync: &Arc<PlanLoadSync>, path: PathBuf, directory: String, query: PlanQuery) {
                load_plan_state(out, sync, path, directory, query);
            }
            fn recompute_plan(&self, out: EventSender, path: PathBuf) { recompute_plan_async(out, path); }
            fn probe_directory(&self, state: &State) { spawn_idle_directory_probe(state); }
        }

        #[cfg(test)]
        #[derive(Default)]
        pub(in crate::gui) struct MemoryView {
            $(pub(in crate::gui) $field: RefCell<$ty>,)*
            pub(super) effects: RefCell<Vec<Effect>>,
            pub(super) stopping: std::cell::Cell<bool>,
            pub(super) credential_visible: std::cell::Cell<bool>,
            pub(super) file_server_saving: std::cell::Cell<bool>,
            pub(super) sharing_deadline: std::cell::Cell<Option<Instant>>,
        }

        #[cfg(test)]
        impl PumpView for MemoryView {
            $(pump_properties!(@memory get $get $field $ty); pump_properties!(@memory set $set $field $ty);)*
            fn wake(&self) { self.record(Effect::Wake); }
            fn quit(&self) { self.record(Effect::Quit); }
            fn stopping(&self) -> bool { self.stopping.get() }
            fn managed_close(&self) -> bool { false }
            fn meeting_pending(&self) -> bool { false }
            fn meeting_saving(&self) -> bool { false }
            fn model_trial_stopping(&self) -> Option<bool> { None }
            fn accounts_reading(&self) -> bool { false }
            fn accounts_saving(&self) -> bool { false }
            fn sharing_operation(&self) -> bool { false }
            fn scheduled_operation(&self) -> bool { false }
            fn welink_operation(&self) -> bool { false }
            fn red_clipboard_operation(&self) -> bool { false }
            fn file_server_saving(&self) -> bool { self.file_server_saving.get() }
            fn credential_page_visible(&self) -> bool {
                self.get_active_page() == PageKey::CodeAgent && self.credential_visible.get()
            }
            fn pump_codeagent(&self, _: &Rc<RefCell<State>>) {}
            fn observe_codeagent(&self, _: &Rc<RefCell<State>>, observing: bool) {
                self.record(Effect::ObserveCodeAgent(observing));
            }
            fn sharing_due(&self, _: &State) -> Option<Instant> {
                self.sharing_deadline.get()
            }
            fn check_markdown(&self, _: &Rc<RefCell<State>>, _: &EventSender) { self.record(Effect::CheckMarkdown); }
            fn launch_markdown(&self, _: &Rc<RefCell<State>>, _: &EventSender, _: markdown::Options) {
                self.record(Effect::LaunchMarkdown);
            }
            fn ensure_snap(&self, _: &Rc<RefCell<State>>) { self.record(Effect::EnsureSnap); }
            fn request_fail_page(&self, _: &Rc<RefCell<State>>, page: usize) { self.record(Effect::FailPage(page)); }
            fn restore_settings(&self, _: &Rc<RefCell<State>>, _: &EventSender) { self.record(Effect::RestoreSettings); }
            fn migration_finished(&self, _: &Rc<RefCell<State>>) { self.record(Effect::MigrationFinished); }
            fn apply_plan_readiness(&self, _: &State, _: Option<&PlanSnapshot>) { self.record(Effect::ApplyReadiness); }
            fn load_plan(&self, _: &EventSender, _: &Arc<PlanLoadSync>, path: PathBuf, directory: String, query: PlanQuery) {
                self.record(Effect::LoadPlan { path, directory, page: query.page.map(|p| (p.start, p.page, p.filter)), summary: query.summary });
            }
            fn recompute_plan(&self, _: EventSender, path: PathBuf) { self.record(Effect::Recompute(path)); }
            fn probe_directory(&self, _: &State) { self.record(Effect::ProbeDirectory); }
        }
    };
    (@decl $mode:ident _ $ty:ty) => {};
    (@decl get $get:ident $ty:ty) => { fn $get(&self) -> $ty; };
    (@decl set $set:ident $ty:ty) => { fn $set(&self, value: $ty); };
    (@window $mode:ident _ $ty:ty) => {};
    (@window get $get:ident $ty:ty) => { fn $get(&self) -> $ty { AppWindow::$get(self) } };
    (@window set $set:ident $ty:ty) => { fn $set(&self, value: $ty) { AppWindow::$set(self, value); } };
    (@memory $mode:ident _ $field:ident $ty:ty) => {};
    (@memory get $get:ident $field:ident $ty:ty) => { fn $get(&self) -> $ty { self.$field.borrow().clone() } };
    (@memory set $set:ident $field:ident $ty:ty) => { fn $set(&self, value: $ty) { *self.$field.borrow_mut() = value; } };
}

pump_properties! {
    acknowledge: (bool) _ set_acknowledge;
    active_page: (PageKey) get_active_page set_active_page;
    active_page_title: (SharedString) _ set_active_page_title;
    busy: (bool) get_busy set_busy;
    confirm_kind: (i32) get_confirm_kind set_confirm_kind;
    confirm_pending: (bool) _ set_confirm_pending;
    confirm_text: (SharedString) _ set_confirm_text;
    convert_detail_open: (bool) _ set_convert_detail_open;
    convert_detail_text: (SharedString) _ set_convert_detail_text;
    convert_start_error: (SharedString) _ set_convert_start_error;
    convert_initializing: (bool) get_convert_initializing set_convert_initializing;
    convert_log_text: (SharedString) _ set_convert_log_text;
    convert_metrics: (SharedString) _ set_convert_metrics;
    convert_preparing: (bool) get_convert_preparing set_convert_preparing;
    convert_progress: (f32) _ set_convert_progress;
    convert_progress_note: (SharedString) _ set_convert_progress_note;
    convert_ready: (bool) _ set_convert_ready;
    convert_runtime_confirmed: (bool) _ set_convert_runtime_confirmed;
    convert_runtime_dir: (SharedString) _ set_convert_runtime_dir;
    convert_runtime_saving: (bool) get_convert_runtime_saving set_convert_runtime_saving;
    convert_status: (SharedString) get_convert_status set_convert_status;
    directory: (SharedString) get_directory set_directory;
    error_text: (SharedString) get_error_text set_error_text;
    extract_directory_draft: (SharedString) get_extract_directory_draft set_extract_directory_draft;
    fail_next_enabled: (bool) _ set_fail_next_enabled;
    fail_page_label: (SharedString) get_fail_page_label set_fail_page_label;
    fail_prev_enabled: (bool) _ set_fail_prev_enabled;
    fail_ready: (bool) get_fail_ready set_fail_ready;
    fail_rows: (ModelRc<FailRow>) _ set_fail_rows;
    fail_total: (i32) _ set_fail_total;
    git_branch: (SharedString) _ set_git_branch;
    git_current: (SharedString) _ set_git_current;
    git_done: (i32) _ set_git_done;
    git_repo: (SharedString) get_git_repo _;
    git_retry: (i32) _ set_git_retry;
    git_retry_wait: (i32) _ set_git_retry_wait;
    git_stage: (SharedString) _ set_git_stage;
    git_state: (SharedString) _ set_git_state;
    git_total: (i32) _ set_git_total;
    git_upstream: (SharedString) _ set_git_upstream;
    has_task: (bool) get_has_task set_has_task;
    log_expanded: (bool) get_log_expanded _;
    log_text: (SharedString) _ set_log_text;
    md_input_dir: (SharedString) get_md_input_dir _;
    md_subpage: (i32) _ set_md_subpage;
    metrics: (SharedString) get_metrics set_metrics;
    notice_text: (SharedString) get_notice_text set_notice_text;
    organizer_directory_draft: (SharedString) get_organizer_directory_draft set_organizer_directory_draft;
    organizer_permanent_delete: (bool) _ set_organizer_permanent_delete;
    panel: (i32) get_panel set_panel;
    paused: (bool) get_paused set_paused;
    plan_delete_count: (i32) _ set_plan_delete_count;
    plan_editable: (bool) get_plan_editable set_plan_editable;
    plan_empty_count: (i32) _ set_plan_empty_count;
    plan_filter: (i32) _ set_plan_filter;
    plan_git_count: (i32) _ set_plan_git_count;
    plan_move_count: (i32) _ set_plan_move_count;
    plan_next_enabled: (bool) _ set_plan_next_enabled;
    plan_page_label: (SharedString) _ set_plan_page_label;
    plan_prev_enabled: (bool) _ set_plan_prev_enabled;
    plans: (ModelRc<PlanRow>) get_plans set_plans;
    progress: (f32) get_progress set_progress;
    progress_note: (SharedString) get_progress_note set_progress_note;
    quarantined_count: (i32) _ set_quarantined_count;
    ready: (bool) get_ready set_ready;
    rules: (ModelRc<RuleRow>) get_rules set_rules;
    runtime_tool: (PageKey) _ set_runtime_tool;
    section: (i32) _ set_section;
    settings_audio_failed: (bool) _ set_settings_audio_failed;
    settings_audio_model_status: (SharedString) _ set_settings_audio_model_status;
    settings_document_status: (SharedString) _ set_settings_document_status;
    settings_ffmpeg_status: (SharedString) _ set_settings_ffmpeg_status;
    settings_load_failed: (bool) _ set_settings_load_failed;
    settings_loaded: (bool) get_settings_loaded set_settings_loaded;
    settings_media_status: (SharedString) _ set_settings_media_status;
    settings_release: (SharedString) _ set_settings_release;
    settings_snapshot_status: (SharedString) _ set_settings_snapshot_status;
    settings_status: (SharedString) _ set_settings_status;
    show_advanced: (bool) _ set_show_advanced;
    snap_asset_detail: (SharedString) _ set_snap_asset_detail;
    snap_asset_status: (SharedString) _ set_snap_asset_status;
    snap_autostart: (bool) get_snap_autostart set_snap_autostart;
    snap_autostart_draft: (bool) get_snap_autostart_draft set_snap_autostart_draft;
    snap_connected: (bool) _ set_snap_connected;
    snap_copy_available: (bool) _ set_snap_copy_available;
    snap_copy_confirming: (bool) get_snap_copy_confirming set_snap_copy_confirming;
    snap_copy_hotkey: (SharedString) get_snap_copy_hotkey set_snap_copy_hotkey;
    snap_copy_hotkey_draft: (SharedString) get_snap_copy_hotkey_draft set_snap_copy_hotkey_draft;
    snap_copy_recording: (bool) get_snap_copy_recording _;
    snap_copy_saving: (bool) get_snap_copy_saving set_snap_copy_saving;
    snap_copy_settings_error: (SharedString) _ set_snap_copy_settings_error;
    snap_error: (SharedString) get_snap_error set_snap_error;
    snap_hotkey: (SharedString) get_snap_hotkey set_snap_hotkey;
    snap_hotkey_draft: (SharedString) get_snap_hotkey_draft set_snap_hotkey_draft;
    snap_hotkey_status: (SharedString) _ set_snap_hotkey_status;
    snap_initializing: (bool) get_snap_initializing set_snap_initializing;
    snap_max_image_kb: (SharedString) get_snap_max_image_kb set_snap_max_image_kb;
    snap_max_image_kb_draft: (SharedString) get_snap_max_image_kb_draft set_snap_max_image_kb_draft;
    snap_model: (SharedString) _ set_snap_model;
    snap_progress: (SharedString) _ set_snap_progress;
    snap_preference_save: (SnapPreferenceSave) get_snap_preference_save set_snap_preference_save;
    snap_ready: (bool) _ set_snap_ready;
    snap_recording: (bool) get_snap_recording _;
    snap_request_pending: (bool) _ set_snap_request_pending;
    snap_service_status: (SharedString) _ set_snap_service_status;
    snap_task: (SharedString) _ set_snap_task;
    status: (SharedString) get_status set_status;
    task_feedback: (SharedString) _ set_task_feedback;
    summary: (SharedString) get_summary set_summary;
    system_dark: (bool) _ set_system_dark;
    theme: (i32) _ set_theme;
    tool_search: (SharedString) _ set_tool_search;
    tools: (ModelRc<ToolRow>) _ set_tools;
    update_install_pending: (bool) get_update_install_pending _;
    update_check_pending: (bool) get_update_check_pending _;
    codeagent_pending: (bool) get_codeagent_pending _;
    system_pressure_pending: (bool) get_system_pressure_pending _;
    proxy_testing: (bool) get_proxy_testing _;
    proxy_writing: (bool) get_proxy_writing _;
    visual_transfer_active: (bool) get_visual_transfer_active _;
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Wake,
    Quit,
    CheckMarkdown,
    ObserveCodeAgent(bool),
    LaunchMarkdown,
    EnsureSnap,
    FailPage(usize),
    RestoreSettings,
    MigrationFinished,
    ApplyReadiness,
    LoadPlan {
        path: PathBuf,
        directory: String,
        page: Option<(i64, usize, Option<String>)>,
        summary: bool,
    },
    Recompute(PathBuf),
    ProbeDirectory,
}

#[cfg(test)]
impl MemoryView {
    fn record(&self, effect: Effect) {
        self.effects.borrow_mut().push(effect);
    }
}
