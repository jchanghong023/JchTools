//! 设置页：设置快照生成、操作门禁与回包接线（自 gui.rs 拆分）。
mod background_status;
use super::{
    ensure_snap_supervisor, gui_activity_in_flight, start_markdown_readiness,
    start_snap_readiness, xberg_settings, AppWindow, Arc, ComponentHandle, Event, EventSender,
    Ordering, PageKey, Rc, RefCell, Result, State,
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

const MANIFEST: &str = include_str!("../../../../resources/markdown-assets.json");
type Fields = serde_json::Map<String, serde_json::Value>;

#[derive(Default)]
pub(super) struct AssetChecks {
    restoring: bool,
    migration_pending: bool,
    pub(super) root: Option<Arc<Path>>,
    pub(super) features_requested: bool,
    pub(super) snap_action_pending: bool,
    pub(super) snap_pending: bool,
    pub(super) convert_pending: [Option<u64>; 2],
    pub(super) convert_active: Option<u64>,
}

impl AssetChecks {
    pub(super) fn startup_pending() -> Self {
        Self {
            restoring: true,
            migration_pending: true,
            ..Self::default()
        }
    }

    pub(super) fn restoring(&self) -> bool {
        self.restoring
    }

    pub(super) fn migration_pending(&self) -> bool {
        self.migration_pending
    }

    fn finish_restore(&mut self, closing: bool, convert_busy: bool) -> Option<Restored> {
        self.restoring = false;
        if closing {
            return None;
        }
        Some(Restored {
            retry_snap_action: std::mem::take(&mut self.snap_action_pending),
            convert_readiness_missed: convert_busy,
        })
    }

    fn should_connect_snap(&self, connected: bool) -> bool {
        !self.migration_pending && !connected
    }

    fn request_features(
        &mut self,
        loaded: bool,
        saving: bool,
        initializing: bool,
        generation: u64,
    ) -> Option<(u64, Option<Arc<Path>>)> {
        if !loaded || saving || initializing || self.features_requested {
            return None;
        }
        self.features_requested = true;
        Some((generation, self.root.clone()))
    }

    fn forget_pending(&mut self) {
        self.features_requested = false;
        self.snap_pending = false;
        self.convert_pending = [None; 2];
        self.convert_active = None;
    }
}

struct Restored {
    retry_snap_action: bool,
    convert_readiness_missed: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Readiness {
    None,
    Markdown,
    Snap,
    Settings,
}

fn readiness(screen: PageKey, restoring: bool) -> Readiness {
    if restoring {
        return Readiness::None;
    }
    match screen {
        PageKey::MarkdownConverter => Readiness::Markdown,
        PageKey::SnapOcr => Readiness::Snap,
        PageKey::Settings => Readiness::Settings,
        _ => Readiness::None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReadinessRequest {
    RetrySnap,
    ConnectSnap,
    Markdown,
    Snap,
    Features(u64, Option<Arc<Path>>),
}

fn dispatch_readiness(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
    request: ReadinessRequest,
) {
    match request {
        ReadinessRequest::RetrySnap => ui.invoke_snap_initialize(),
        ReadinessRequest::ConnectSnap => ensure_snap_supervisor(state),
        ReadinessRequest::Markdown => start_markdown_readiness(ui, state, out),
        ReadinessRequest::Snap => start_snap_readiness(ui, state),
        ReadinessRequest::Features(generation, root) => {
            let out = out.clone();
            std::thread::spawn(move || {
                load_features(generation, root.as_deref(), |event| {
                    let _ = out.send(event);
                });
            });
        }
    }
}

fn load_features(generation: u64, root: Option<&Path>, publish: impl FnOnce(Event)) {
    publish(features_event(generation, feature_payload(root)));
}

pub(super) fn restore_finished(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    restore_finished_with(ui, state, |request| {
        dispatch_readiness(ui, state, out, request)
    });
}

fn restore_finished_with(
    ui: &AppWindow,
    state: &RefCell<State>,
    mut request: impl FnMut(ReadinessRequest),
) {
    let retry_snap_action = {
        let mut state = state.borrow_mut();
        let closing = state.close_after;
        let convert_busy = ui.get_active_page() == PageKey::MarkdownConverter && (ui.get_busy() || ui.get_convert_preparing());
        let Some(restored) = state.asset_checks.finish_restore(closing, convert_busy) else {
            return;
        };
        state.convert_readiness_missed |= restored.convert_readiness_missed;
        restored.retry_snap_action
    };
    if retry_snap_action {
        request(ReadinessRequest::RetrySnap);
    }
    page_changed_with(ui, state, request);
}

pub(super) fn startup_migration_finished(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    if migration_allows_snap(ui, state, super::exit_stopping) {
        ensure_snap_supervisor(state);
    }
}

fn migration_allows_snap(
    ui: &AppWindow,
    state: &RefCell<State>,
    stopping: impl FnOnce() -> bool,
) -> bool {
    state.borrow_mut().asset_checks.migration_pending = false;
    // 通知直接进入安装时，后台可能已正常退出，不能在交接期间将它重新拉起。
    !ui.get_update_handoff() && !stopping() && should_connect_snap(state)
}

fn should_connect_snap(state: &RefCell<State>) -> bool {
    let state = state.borrow();
    state
        .asset_checks
        .should_connect_snap(state.snap_commands.is_some())
}

pub(super) fn page_changed(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    page_changed_with(ui, state, |request| {
        dispatch_readiness(ui, state, out, request)
    });
}

fn page_changed_with(
    ui: &AppWindow,
    state: &RefCell<State>,
    mut request: impl FnMut(ReadinessRequest),
) {
    let screen = ui.get_active_page();
    if screen == PageKey::SnapOcr && should_connect_snap(state) {
        request(ReadinessRequest::ConnectSnap);
    }
    let restoring = state.borrow().asset_checks.restoring();
    match readiness(screen, restoring) {
        Readiness::Markdown => request(ReadinessRequest::Markdown),
        Readiness::Snap => request(ReadinessRequest::Snap),
        Readiness::Settings => {
            let features = {
                let mut state = state.borrow_mut();
                let generation = state.settings_generation;
                state.asset_checks.request_features(
                    ui.get_settings_loaded(),
                    ui.get_convert_runtime_saving(),
                    ui.get_convert_initializing(),
                    generation,
                )
            };
            if let Some((generation, root)) = features {
                request(ReadinessRequest::Features(generation, root));
            }
            request(ReadinessRequest::Snap);
        }
        Readiness::None => {}
    }
}

fn features_event(generation: u64, result: Result<Fields, String>) -> Event {
    match result {
        Ok(fields) => Event::Notice(format!(
            "SETTINGS_FEATURES|{generation}|{}",
            serde_json::Value::Object(fields)
        )),
        Err(error) => Event::Error(format!("SETTINGS_FEATURES_ERR|{generation}|{error}")),
    }
}

pub(super) fn startup_payload() -> Result<String, String> {
    encode_snapshot(xberg_settings::effective_directory_with_warning(), false)
}

fn encode_snapshot(
    directory: Result<(Option<PathBuf>, Option<String>), String>,
    include_features: bool,
) -> Result<String, String> {
    let (active, warning) = directory?;
    let mut fields = if include_features {
        feature_payload(active.as_deref())?
    } else {
        Fields::new()
    };
    insert_snapshot(&mut fields, active.as_deref(), warning);
    Ok(serde_json::Value::Object(fields).to_string())
}

fn insert_snapshot(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    active: Option<&Path>,
    warning: Option<String>,
) {
    let active = active.map(|path| path.display().to_string());
    fields.insert(
        "active".into(),
        serde_json::json!(active
            .as_deref()
            .map(jchtools_file_core::platform::display_path_text)),
    );
    fields.insert("runtime_root".into(), active.into());
    fields.insert("migration_warning".into(), warning.into());
}

/// 所有状态来自唯一生效目录；只检查成员存在，不加载模型或联网。
fn settings_payload(
    read_directory: impl FnOnce() -> Result<(Option<PathBuf>, Option<String>), String>,
) -> Result<String, String> {
    encode_snapshot(read_directory(), true)
}

fn feature_payload(active: Option<&Path>) -> Result<Fields, String> {
    feature_payload_from(active, MANIFEST)
}

fn feature_payload_from(active: Option<&Path>, manifest: &str) -> Result<Fields, String> {
    let feature_status = |scenario: &str| {
        active.map_or("未找到运行目录", |path| {
            if jchtools_xberg::xberg_runtime::validate_assets(path, scenario).is_ok() {
                "已安装"
            } else {
                "组件缺失"
            }
        })
    };
    let manifest: serde_json::Value =
        serde_json::from_str(manifest).map_err(|error| format!("无法读取运行资产清单：{error}"))?;
    let audio_status = |ffmpeg: bool| {
        let Some(root) = active else {
            return "未下载";
        };
        let members = manifest["xberg"]["members"].as_array();
        let (required, present) = members
            .into_iter()
            .flatten()
            .filter_map(|member| member["path"].as_str())
            .filter(|path| {
                if ffmpeg {
                    path.starts_with("ffmpeg/")
                } else {
                    path.starts_with("models/sense_voice_") || path.starts_with("models/vad/")
                }
            })
            .fold((0usize, 0usize), |(required, present), path| {
                (
                    required + 1,
                    present + usize::from(root.join(path).is_file()),
                )
            });
        if required == 0 {
            "资产清单缺失"
        } else if present == required {
            "已就绪"
        } else if present != 0 {
            "资产不完整，请补齐"
        } else {
            "未下载"
        }
    };
    let release = active.map(|root| {
        let receipt = std::fs::read(root.join("jchtools-xberg-release.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        receipt
            .as_ref()
            .filter(|value| value["owner"] == "JchTools-bundled-xberg-v1")
            .and_then(|value| value["tag"].as_str())
            .map_or_else(
                || "当前目录未提供有效的随包发布记录；音频下载需要匹配的发布记录".to_string(),
                |tag| format!("随包版本：{tag}；来源：jchanghong023/xberg 正式发布"),
            )
    });
    let media_status = if active
        .is_some_and(|path| jchtools_xberg::xberg_runtime::validate_assets(path, "media").is_ok())
    {
        "已就绪"
    } else {
        "未就绪，请主动下载音频资产"
    };
    Ok([
        ("release", serde_json::json!(release)),
        ("document_status", feature_status("document").into()),
        ("snapshot_status", feature_status("snapshot").into()),
        ("ffmpeg_status", audio_status(true).into()),
        ("audio_model_status", audio_status(false).into()),
        ("media_status", media_status.into()),
    ]
    .into_iter()
    .map(|(name, value)| (name.into(), value))
    .collect())
}

fn publish_settings_result(
    generation: u64,
    result: Result<String, String>,
    refresh_features: impl FnOnce() -> Result<Fields, String>,
    mut emit: impl FnMut(Event),
) {
    let event = match result {
        Ok(payload) => Event::Notice(format!("SETTINGS_READY|{generation}|{payload}")),
        Err(error) => {
            // 刷新缺损组件状态，但不替换活动来源或失败文案。
            if let Ok(mut features) = refresh_features() {
                features.remove("release");
                emit(features_event(generation, Ok(features)));
            }
            Event::Error(format!("SETTINGS_ERROR|{generation}|{error}"))
        }
    };
    emit(event);
}

#[derive(Debug, PartialEq, Eq)]
enum SettingsWork {
    Reload,
    Check,
    Download,
}

#[derive(Debug, PartialEq, Eq)]
enum SettingsAction {
    Ignore,
    Status(&'static str),
    Start(SettingsWork),
}

#[derive(Default)]
struct SettingsGate {
    paused: bool,
    loaded: bool,
    load_failed: bool,
    busy: bool,
    confirming: bool,
    closing: bool,
    runtime_confirmed: bool,
}

impl SettingsGate {
    fn action(&self, action: &str) -> SettingsAction {
        if self.paused
            || !(self.loaded || action == "check" && self.load_failed)
            || self.busy
            || self.confirming
            || self.closing
        {
            return SettingsAction::Ignore;
        }
        match action {
            "check" if !self.loaded => SettingsAction::Start(SettingsWork::Reload),
            "check" => SettingsAction::Start(SettingsWork::Check),
            "download" if self.runtime_confirmed => SettingsAction::Start(SettingsWork::Download),
            "download" => SettingsAction::Status("未找到共享运行目录，请使用安装包修复或重装"),
            _ => SettingsAction::Status("未知设置操作"),
        }
    }
}

fn cancel_download(cancel: Option<&AtomicBool>) -> Option<&'static str> {
    cancel?.store(true, Ordering::Release);
    Some("正在取消音频资产下载；已验证资产保持不变")
}

enum SettingsJob {
    Reload,
    Check,
    Download(Arc<AtomicBool>),
}

impl SettingsJob {
    fn run(
        self,
        required_root: impl FnOnce() -> Result<PathBuf, String>,
        ensure_document_notice: impl FnOnce() -> Result<(), String>,
        download_audio: impl FnOnce(&AtomicBool) -> Result<PathBuf, String>,
        settings: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, String> {
        match self {
            // 读取失败后的离线恢复不依赖引擎存在，也不下载或改写来源。
            Self::Reload => {}
            Self::Check => {
                let saved = required_root()?;
                jchtools_xberg::xberg_runtime::validate_assets(&saved, "engine")?;
                ensure_document_notice()?;
            }
            Self::Download(cancel) => {
                download_audio(&cancel)?;
            }
        }
        settings()
    }
}

fn begin_settings(state: &mut State, work: SettingsWork) -> (u64, SettingsJob) {
    state.settings_generation = state.settings_generation.wrapping_add(1);
    state.convert_readiness_generation = state.convert_readiness_generation.wrapping_add(1);
    state.snap_generation = state.snap_generation.wrapping_add(1);
    state.asset_checks.forget_pending();
    let (job, cancel) = match work {
        SettingsWork::Reload => (SettingsJob::Reload, None),
        SettingsWork::Check => (SettingsJob::Check, None),
        SettingsWork::Download => {
            let cancel = Arc::new(AtomicBool::new(false));
            (SettingsJob::Download(Arc::clone(&cancel)), Some(cancel))
        }
    };
    state.convert_init_cancel = cancel;
    (state.settings_generation, job)
}

pub(super) fn wire_settings(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    background_status::wire(ui);
    let out = out.clone();
    wire_settings_with(ui, state, super::exit_paused, move |request| {
        let out = out.clone();
        std::thread::spawn(move || {
            execute_settings(
                request,
                xberg_settings::required,
                jchtools_assets::runtime_assets::ensure_document_notice,
                |cancel, progress| jchtools_assets::runtime_assets::download_audio_runtime(cancel, progress),
                xberg_settings::effective_directory_with_warning,
                xberg_settings::effective_directory,
                |event| {
                    let _ = out.send(event);
                },
            );
        });
    });
}

fn wire_settings_with(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    paused: impl Fn() -> bool + 'static,
    launch: impl Fn((u64, SettingsJob)) + 'static,
) {
    let weak = ui.as_weak();
    let state = state.clone();
    ui.on_settings_action(move |action| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if let Some(request) = handle_settings(&ui, &state, action.as_str(), &paused) {
            launch(request);
        }
    });
}

fn handle_settings(
    ui: &AppWindow,
    state: &RefCell<State>,
    action: &str,
    paused: impl FnOnce() -> bool,
) -> Option<(u64, SettingsJob)> {
    if action == "cancel" {
        if let Some(status) = cancel_download(state.borrow().convert_init_cancel.as_deref()) {
            ui.set_settings_status(status.into());
        }
        return None;
    }
    let gate = SettingsGate {
        paused: paused(),
        loaded: ui.get_settings_loaded(),
        load_failed: ui.get_settings_load_failed(),
        busy: gui_activity_in_flight(ui),
        confirming: ui.get_confirm_kind() != 0,
        closing: state.borrow().close_after,
        runtime_confirmed: ui.get_convert_runtime_confirmed(),
    };
    let work = match gate.action(action) {
        SettingsAction::Ignore => return None,
        SettingsAction::Status(status) => {
            ui.set_settings_status(status.into());
            return None;
        }
        SettingsAction::Start(work) => work,
    };
    ui.set_convert_ready(false);
    ui.set_snap_ready(false);
    let (generation, job) = begin_settings(&mut state.borrow_mut(), work);
    let downloading = matches!(&job, SettingsJob::Download(_));
    ui.set_convert_initializing(downloading);
    ui.set_convert_runtime_saving(!downloading);
    ui.set_settings_status("正在处理，请稍候…".into());
    if downloading {
        ui.set_settings_audio_failed(false);
    }
    Some((generation, job))
}

fn execute_settings(
    (generation, job): (u64, SettingsJob),
    required_root: impl FnOnce() -> Result<PathBuf, String>,
    ensure_document_notice: impl FnOnce() -> Result<(), String>,
    download: impl FnOnce(&AtomicBool, &mut dyn FnMut(String)) -> Result<PathBuf, String>,
    read_directory: impl FnOnce() -> Result<(Option<PathBuf>, Option<String>), String>,
    refresh_directory: impl FnOnce() -> Result<Option<PathBuf>, String>,
    mut publish: impl FnMut(Event),
) {
    let result = job.run(
        required_root,
        ensure_document_notice,
        |cancel| {
            download(cancel, &mut |message| {
                publish(Event::Status(format!(
                    "SETTINGS_PROGRESS|{generation}|{message}"
                )));
            })
        },
        || settings_payload(read_directory),
    );
    publish_settings_result(
        generation,
        result,
        || refresh_directory().and_then(|root| feature_payload(root.as_deref())),
        publish,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const RECEIPT: &str = "jchtools-xberg-release.json";
    const VAD: &str = "models/vad/silero_vad.onnx";
    const DECODER: &str = "ffmpeg/avcodec-63.dll";
    const SNAPSHOT_MODEL: &str = "models/snapshot-ocr/det.onnx";

    fn file(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn complete_fixture(root: &Path) {
        let manifest: Value = serde_json::from_str(MANIFEST).unwrap();
        for entry in manifest["xberg"]["members"].as_array().unwrap() {
            file(
                root,
                entry["path"].as_str().unwrap(),
                "只验证隔离目录成员是否在场",
            );
        }
    }

    #[test]
    fn restoring_settings_defers_feature_query_then_reads_only_the_active_root() {
        let ui = crate::gui::model_fixture::model();
        ui.set_active_page(PageKey::Settings);
        ui.set_settings_loaded(true);
        let root = tempfile::tempdir().unwrap();
        file(root.path(), VAD, "合成占位资产");
        let state = RefCell::new(super::super::run::initial_state());
        {
            let mut state = state.borrow_mut();
            state.asset_checks = AssetChecks::startup_pending();
            state.asset_checks.root = Some(Arc::from(root.path()));
            state.asset_checks.snap_action_pending = true;
            state.settings_generation = 23;
        }

        page_changed_with(&ui, &state, |_| panic!("恢复期间不能提前请求资产状态"));
        let mut requests = Vec::new();
        restore_finished_with(&ui, &state, |request| requests.push(request));
        assert_eq!(
            requests,
            [
                ReadinessRequest::RetrySnap,
                ReadinessRequest::Features(23, Some(Arc::from(root.path()))),
                ReadinessRequest::Snap,
            ]
        );
        if let ReadinessRequest::Features(generation, path) = &requests[1] {
            load_features(*generation, path.as_deref(), |event| {
                let Event::Notice(message) = event else {
                    panic!("临时资产目录应产生状态回包")
                };
                let payload = message.strip_prefix("SETTINGS_FEATURES|23|").unwrap();
                let fields: Value = serde_json::from_str(payload).unwrap();
                assert_eq!(fields["audio_model_status"], "资产不完整，请补齐");
                assert_eq!(fields["ffmpeg_status"], "未下载");
            });
        }
        requests.clear();
        page_changed_with(&ui, &state, |request| requests.push(request));
        assert_eq!(requests, [ReadinessRequest::Snap]);
    }

    #[test]
    fn migration_and_shutdown_gate_snapshot_connection_separately_from_readiness() {
        let ui = crate::gui::model_fixture::model();
        let state = RefCell::new(super::super::run::initial_state());
        state.borrow_mut().asset_checks = AssetChecks::startup_pending();
        ui.set_active_page(PageKey::SnapOcr);
        page_changed_with(&ui, &state, |_| panic!("迁移尚未完成"));

        ui.set_update_handoff(true);
        assert!(!migration_allows_snap(&ui, &state, || panic!(
            "已交接给安装器"
        )));
        assert!(!state.borrow().asset_checks.migration_pending());
        ui.set_update_handoff(false);
        assert!(!migration_allows_snap(&ui, &state, || true));
        assert!(migration_allows_snap(&ui, &state, || false));

        let live = RefCell::new(Vec::new());
        page_changed_with(&ui, &state, |request| live.borrow_mut().push(request));
        assert_eq!(*live.borrow(), [ReadinessRequest::ConnectSnap]);

        ui.set_active_page(PageKey::MarkdownConverter);
        ui.set_convert_preparing(true);
        live.borrow_mut().clear();
        restore_finished_with(&ui, &state, |request| live.borrow_mut().push(request));
        assert_eq!(*live.borrow(), [ReadinessRequest::Markdown]);
        assert!(state.borrow().convert_readiness_missed);

        state.borrow_mut().close_after = true;
        restore_finished_with(&ui, &state, |_| panic!("关窗后不得重试或重查组件"));
    }

    fn settings_requests(
        ui: &AppWindow,
        state: &Rc<RefCell<State>>,
    ) -> Rc<RefCell<Option<(u64, SettingsJob)>>> {
        let pending = Rc::new(RefCell::new(None));
        let launch = pending.clone();
        wire_settings_with(
            ui,
            state,
            || false,
            move |request| {
                assert!(
                    launch.replace(Some(request)).is_none(),
                    "上一个设置操作尚未完成"
                );
            },
        );
        pending
    }

    fn settings_pump(state: &Rc<RefCell<State>>) -> super::super::UiPump {
        let (channel, receiver) = super::super::control::event_channel();
        super::super::UiPump::new(receiver, state.clone(), EventSender::new(channel))
    }

    #[test]
    fn download_ui_reports_progress_cancellation_and_keeps_existing_asset_status() {
        let ui = crate::gui::model_fixture::model();
        ui.set_active_page(PageKey::Organizer);
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let pending = settings_requests(&ui, &state);
        ui.set_settings_loaded(true);
        ui.set_settings_audio_failed(true);
        ui.set_convert_ready(true);
        ui.set_snap_ready(true);
        ui.set_settings_release("已展示随包来源".into());

        ui.invoke_settings_action("download".into());
        assert!(ui.get_settings_status().contains("未找到共享运行目录"));
        assert!(ui.get_convert_ready() && ui.get_snap_ready());
        ui.set_convert_runtime_confirmed(true);
        ui.set_confirm_kind(5);
        ui.invoke_settings_action("download".into());
        assert!(!ui.get_convert_initializing());

        ui.set_confirm_kind(0);
        ui.invoke_settings_action("download".into());
        let request = pending.take().expect("允许下载后取得后台任务");
        let root = tempfile::tempdir().unwrap();
        complete_fixture(root.path());
        std::fs::remove_file(root.path().join(VAD)).unwrap();
        file(
            root.path(),
            RECEIPT,
            r#"{"owner":"JchTools-bundled-xberg-v1","tag":"预先可信版本"}"#,
        );
        assert!(ui.get_convert_initializing() && !ui.get_convert_runtime_saving());
        assert!(!ui.get_settings_audio_failed());
        assert!(!ui.get_convert_ready() && !ui.get_snap_ready());
        assert!(ui.get_settings_status().contains("正在处理"));
        ui.invoke_settings_action("check".into());
        assert!(
            !ui.get_convert_runtime_saving(),
            "下载在途必须阻止另一个设置操作"
        );

        let mut events = Vec::new();
        execute_settings(
            request,
            || panic!("下载器负责目录检查"),
            || panic!("不写文档通知"),
            |signal, progress| {
                progress("正在检查清单".into());
                ui.invoke_settings_action("cancel".into());
                assert!(ui.get_settings_status().contains("已验证资产保持不变"));
                assert!(signal.load(Ordering::Acquire));
                Err("下载已取消".into())
            },
            || panic!("取消不读取完整成功快照"),
            || Ok(Some(root.path().to_owned())),
            |event| events.push(event),
        );
        let [Event::Status(progress), Event::Notice(features), Event::Error(error)] =
            events.as_slice()
        else {
            panic!("取消应保留进度，并刷新真实组件状态后报告失败")
        };
        assert_eq!(progress, "SETTINGS_PROGRESS|1|正在检查清单");
        assert_eq!(error, "SETTINGS_ERROR|1|下载已取消");
        let updated: Value =
            serde_json::from_str(features.strip_prefix("SETTINGS_FEATURES|1|").unwrap()).unwrap();
        assert_eq!(updated["ffmpeg_status"], "已就绪");
        assert_eq!(updated["audio_model_status"], "资产不完整，请补齐");
        assert!(updated.get("release").is_none());
        let pump = settings_pump(&state);
        pump.apply_notice_settings_protocol(&ui, features);
        pump.apply_error_settings_protocol(&ui, error);
        assert_eq!(ui.get_settings_ffmpeg_status().as_str(), "已就绪");
        assert_eq!(ui.get_settings_release().as_str(), "已展示随包来源");
        assert_eq!(ui.get_settings_status().as_str(), "下载已取消");
        assert!(ui.get_settings_audio_failed());
        assert!(!ui.get_convert_initializing() && !ui.get_convert_runtime_saving());
    }

    #[test]
    fn check_button_reloads_failed_settings_without_requesting_engine_or_download() {
        let ui = crate::gui::model_fixture::model();
        ui.set_active_page(PageKey::Organizer);
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let pending = settings_requests(&ui, &state);
        let status = ui.get_settings_status();
        ui.invoke_settings_action("cancel".into());
        assert_eq!(ui.get_settings_status(), status);
        ui.set_settings_load_failed(true);
        ui.invoke_settings_action("check".into());
        let request = pending.take().expect("加载失败允许离线重读");
        assert!(ui.get_convert_runtime_saving() && !ui.get_convert_initializing());
        let mut events = Vec::new();
        execute_settings(
            request,
            || panic!("重读不要求已确认目录"),
            || panic!("重读不写通知"),
            |_, _| panic!("重读不下载"),
            || Ok((None, Some("离线保留目录迁移警告".into()))),
            || panic!("成功无需单独刷新"),
            |event| events.push(event),
        );
        let [Event::Notice(message)] = events.as_slice() else {
            panic!("离线重读应返回设置快照")
        };
        assert!(message.starts_with("SETTINGS_READY|1|"));
        let pump = settings_pump(&state);
        pump.apply_notice_settings_protocol(&ui, r#"SETTINGS_READY|0|{"active":"迟到的旧目录"}"#);
        assert!(ui.get_convert_runtime_saving());
        assert!(!ui.get_settings_loaded());
        pump.apply_notice_settings_protocol(&ui, message);
        assert!(ui.get_settings_loaded());
        assert!(!ui.get_settings_load_failed() && !ui.get_convert_runtime_saving());
        assert_eq!(ui.get_settings_status().as_str(), "离线保留目录迁移警告");

        ui.invoke_settings_action("陌生命令".into());
        assert_eq!(ui.get_settings_status().as_str(), "未知设置操作");
    }

    #[test]
    fn startup_defers_asset_checks_and_preserves_directory_warning() {
        let directory = PathBuf::from("synthetic-runtime");
        let snapshot: Value = serde_json::from_str(
            &encode_snapshot(Ok((Some(directory), Some("已保留原来源".into()))), false).unwrap(),
        )
        .unwrap();
        assert_eq!(
            snapshot,
            json!({
                "active": "synthetic-runtime",
                "runtime_root": "synthetic-runtime",
                "migration_warning": "已保留原来源"
            })
        );
        assert_eq!(
            encode_snapshot(Err("无法读取活动目录".into()), true),
            Err("无法读取活动目录".into())
        );
    }

    #[test]
    fn settings_without_an_active_directory_never_report_assets_ready() {
        let payload: Value =
            serde_json::from_str(&encode_snapshot(Ok((None, None)), true).unwrap()).unwrap();
        assert_eq!(
            payload,
            json!({
                "active": null, "runtime_root": null, "migration_warning": null, "release": null,
                "document_status": "未找到运行目录", "snapshot_status": "未找到运行目录",
                "ffmpeg_status": "未下载", "audio_model_status": "未下载",
                "media_status": "未就绪，请主动下载音频资产",
            })
        );
    }

    #[test]
    fn settings_distinguish_missing_partial_and_ready_assets_in_the_same_root() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let missing = feature_payload(Some(root)).unwrap();
        assert_eq!(missing["document_status"], "组件缺失");
        assert_eq!(missing["snapshot_status"], "组件缺失");
        assert_eq!(missing["ffmpeg_status"], "未下载");
        assert_eq!(missing["audio_model_status"], "未下载");
        assert!(missing["release"].as_str().unwrap().contains("未提供有效"));

        file(root, VAD, "合成资产");
        std::fs::create_dir_all(root.join(DECODER)).unwrap();
        let partial = feature_payload(Some(root)).unwrap();
        assert_eq!(partial["ffmpeg_status"], "未下载");
        assert_eq!(partial["audio_model_status"], "资产不完整，请补齐");
        assert_eq!(partial["media_status"], "未就绪，请主动下载音频资产");

        std::fs::remove_dir(root.join(DECODER)).unwrap();
        complete_fixture(root);
        file(
            root,
            RECEIPT,
            r#"{"owner":"JchTools-bundled-xberg-v1","tag":"v-isolated"}"#,
        );
        let ready = feature_payload(Some(root)).unwrap();
        assert_eq!(
            ready["release"],
            "随包版本：v-isolated；来源：jchanghong023/xberg 正式发布"
        );
        assert_eq!(ready["document_status"], "已安装");
        assert_eq!(ready["snapshot_status"], "已安装");
        assert_eq!(ready["audio_model_status"], "已就绪");
        assert_eq!(ready["ffmpeg_status"], "已就绪");
        assert_eq!(ready["media_status"], "已就绪");

        std::fs::remove_file(root.join(SNAPSHOT_MODEL)).unwrap();
        std::fs::remove_file(root.join(DECODER)).unwrap();
        let damaged = feature_payload(Some(root)).unwrap();
        assert_eq!(damaged["document_status"], "已安装");
        assert_eq!(damaged["snapshot_status"], "组件缺失");
        assert_eq!(damaged["ffmpeg_status"], "资产不完整，请补齐");
        assert_eq!(damaged["audio_model_status"], "已就绪");
        assert_eq!(damaged["media_status"], "未就绪，请主动下载音频资产");
    }

    #[test]
    fn incomplete_manifest_and_untrusted_release_are_not_reported_ready() {
        let root = tempfile::tempdir().unwrap();
        file(
            root.path(),
            RECEIPT,
            r#"{"owner":"some-other-package","tag":"v-untrusted"}"#,
        );
        let fields = feature_payload_from(
            Some(root.path()),
            r#"{"xberg":{"members":[{"path":"unrelated"}]}}"#,
        )
        .unwrap();
        assert_eq!(fields["ffmpeg_status"], "资产清单缺失");
        assert_eq!(fields["audio_model_status"], "资产清单缺失");
        assert!(fields["release"].as_str().unwrap().contains("未提供有效"));
        assert!(feature_payload_from(Some(root.path()), "{")
            .unwrap_err()
            .contains("无法读取运行资产清单"));
    }

    #[test]
    fn restore_defers_readiness_without_consuming_cancelled_window_actions() {
        let mut checks = AssetChecks::startup_pending();
        checks.snap_action_pending = true;
        assert!(checks.migration_pending());
        assert!(!checks.should_connect_snap(false));
        assert_eq!(readiness(PageKey::MarkdownConverter, checks.restoring()), Readiness::None);
        assert!(checks.finish_restore(true, true).is_none());
        assert!(checks.snap_action_pending);
        let restored = checks.finish_restore(false, true).unwrap();
        assert!(restored.convert_readiness_missed && restored.retry_snap_action);
        assert!(
            !checks
                .finish_restore(false, false)
                .unwrap()
                .retry_snap_action
        );
        assert_eq!(readiness(PageKey::MarkdownConverter, checks.restoring()), Readiness::Markdown);
        assert_eq!(readiness(PageKey::SnapOcr, checks.restoring()), Readiness::Snap);
        assert_eq!(readiness(PageKey::Settings, checks.restoring()), Readiness::Settings);
        assert_eq!(readiness(PageKey::Organizer, checks.restoring()), Readiness::None);
        checks.migration_pending = false;
        assert!(checks.should_connect_snap(false));
        assert!(!checks.should_connect_snap(true));
    }

    #[test]
    fn settings_features_only_query_stable_loaded_generation_and_reset_for_new_operation() {
        let mut checks = AssetChecks {
            root: Some(Arc::from(Path::new("first-runtime"))),
            ..AssetChecks::default()
        };
        for (loaded, saving, initializing) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            assert!(checks
                .request_features(loaded, saving, initializing, 7)
                .is_none());
        }
        let (generation, path) = checks.request_features(true, false, false, 7).unwrap();
        assert_eq!(generation, 7);
        assert_eq!(path.as_deref(), Some(Path::new("first-runtime")));
        assert!(checks.request_features(true, false, false, 7).is_none());
        checks.forget_pending();
        checks.root = Some(Arc::from(Path::new("new-runtime")));
        let (generation, path) = checks.request_features(true, false, false, 8).unwrap();
        assert_eq!(generation, 8);
        assert_eq!(path.as_deref(), Some(Path::new("new-runtime")));
    }

    #[test]
    fn only_failed_load_can_retry_offline_and_other_activity_keeps_operations_blocked() {
        let mut gate = SettingsGate::default();
        assert_eq!(gate.action("check"), SettingsAction::Ignore);
        gate.load_failed = true;
        assert_eq!(
            gate.action("check"),
            SettingsAction::Start(SettingsWork::Reload)
        );
        assert_eq!(gate.action("download"), SettingsAction::Ignore);

        gate.loaded = true;
        assert_eq!(
            gate.action("check"),
            SettingsAction::Start(SettingsWork::Check)
        );
        assert_eq!(
            gate.action("download"),
            SettingsAction::Status("未找到共享运行目录，请使用安装包修复或重装")
        );
        gate.runtime_confirmed = true;
        assert_eq!(
            gate.action("download"),
            SettingsAction::Start(SettingsWork::Download)
        );
        assert_eq!(
            gate.action("unexpected"),
            SettingsAction::Status("未知设置操作")
        );

        for gate in [
            SettingsGate {
                loaded: true,
                paused: true,
                ..SettingsGate::default()
            },
            SettingsGate {
                loaded: true,
                busy: true,
                ..SettingsGate::default()
            },
            SettingsGate {
                loaded: true,
                confirming: true,
                ..SettingsGate::default()
            },
            SettingsGate {
                loaded: true,
                closing: true,
                ..SettingsGate::default()
            },
        ] {
            assert_eq!(gate.action("check"), SettingsAction::Ignore);
        }
    }

    #[test]
    fn failed_load_retry_does_not_validate_or_install_and_normal_check_rejects_missing_engine() {
        let reloaded = SettingsJob::Reload
            .run(
                || panic!("重读设置不要求已确认引擎目录"),
                || panic!("重读不得写入文档通知"),
                |_| panic!("重读不得下载"),
                || encode_snapshot(Ok((None, None)), true),
            )
            .unwrap();
        assert!(reloaded.contains("未找到运行目录"));

        let root = tempfile::tempdir().unwrap();
        let error = SettingsJob::Check
            .run(
                || Ok(root.path().to_owned()),
                || panic!("缺少引擎时不得继续处理文档通知"),
                |_| panic!("检查不得下载"),
                || panic!("缺少引擎不能发成功快照"),
            )
            .unwrap_err();
        assert!(error.contains("缺失"));

        complete_fixture(root.path());
        let result = SettingsJob::Check.run(
            || Ok(root.path().to_owned()),
            || Err("无法保存通知".into()),
            |_| panic!("检查不得下载"),
            || panic!("通知失败后不能发成功快照"),
        );
        assert_eq!(result, Err("无法保存通知".into()));
    }

    #[test]
    fn new_settings_operation_invalidates_both_asset_checks_and_old_cancellation() {
        let mut state = super::super::run::initial_state();
        state.settings_generation = 41;
        state.convert_readiness_generation = 17;
        state.snap_generation = u64::MAX;
        state.asset_checks.features_requested = true;
        state.asset_checks.snap_pending = true;
        state.asset_checks.convert_pending = [Some(17), Some(17)];
        state.asset_checks.convert_active = Some(17);
        let old_signal = Arc::new(AtomicBool::new(false));
        state.convert_init_cancel = Some(Arc::clone(&old_signal));

        let (generation, job) = begin_settings(&mut state, SettingsWork::Check);
        assert!(matches!(job, SettingsJob::Check));
        assert_eq!(generation, 42);
        assert_eq!(state.convert_readiness_generation, 18);
        assert_eq!(state.snap_generation, 0);
        assert_eq!(state.asset_checks.convert_pending, [None, None]);
        assert_eq!(state.asset_checks.convert_active, None);
        assert!(!state.asset_checks.snap_pending);
        assert!(state
            .asset_checks
            .request_features(true, false, false, generation)
            .is_some());
        assert!(cancel_download(state.convert_init_cancel.as_deref()).is_none());
        assert!(!old_signal.load(Ordering::Acquire));
        assert!(matches!(
            begin_settings(&mut state, SettingsWork::Reload).1,
            SettingsJob::Reload
        ));
    }

    #[test]
    fn cancellation_is_sent_to_active_download_and_does_not_publish_success() {
        assert_eq!(cancel_download(None), None);
        let mut state = super::super::run::initial_state();
        let (_, job) = begin_settings(&mut state, SettingsWork::Download);
        let result = job.run(
            || panic!("下载自行检查活动目录"),
            || panic!("下载不得处理文档通知"),
            |cancel| {
                assert!(!cancel.load(Ordering::Acquire));
                assert!(cancel_download(state.convert_init_cancel.as_deref())
                    .unwrap()
                    .contains("已验证资产保持不变"));
                assert!(cancel.load(Ordering::Acquire));
                Err("下载已取消".into())
            },
            || panic!("取消后不得报告本次下载成功"),
        );
        assert_eq!(result, Err("下载已取消".into()));
    }

    #[test]
    fn failed_action_refreshes_status_before_error_without_replacing_release() {
        let mut events = Vec::new();
        publish_settings_result(
            11,
            Err("下载失败 | 校验失败".into()),
            || {
                Ok(Fields::from_iter([
                    ("release".into(), json!("错误版本")),
                    ("ffmpeg_status".into(), json!("资产不完整，请补齐")),
                ]))
            },
            |event| events.push(event),
        );
        assert!(matches!(&events[0], Event::Notice(message)
            if message == r#"SETTINGS_FEATURES|11|{"ffmpeg_status":"资产不完整，请补齐"}"#));
        assert!(matches!(&events[1], Event::Error(message)
            if message == "SETTINGS_ERROR|11|下载失败 | 校验失败"));
        events.clear();
        publish_settings_result(
            12,
            Err("读取失败".into()),
            || Err("也无法刷新".into()),
            |event| events.push(event),
        );
        assert!(
            matches!(events.as_slice(), [Event::Error(message)] if message == "SETTINGS_ERROR|12|读取失败")
        );
        events.clear();
        publish_settings_result(
            13,
            Ok("{}".into()),
            || panic!("成功不应再刷新"),
            |event| events.push(event),
        );
        assert!(
            matches!(events.as_slice(), [Event::Notice(message)] if message == "SETTINGS_READY|13|{}")
        );
        assert!(
            matches!(features_event(14, Err("清单不可读".into())), Event::Error(message)
            if message == "SETTINGS_FEATURES_ERR|14|清单不可读")
        );
    }
}
