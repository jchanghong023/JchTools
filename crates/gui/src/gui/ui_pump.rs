//! 界面事件泵：排空回包、上屏日志并按需刷新运行指标。
use super::{
    apply_idle_directory_messages, control, log_panel_text,
    log_panel_visible, organizer_summary, push_event_log, wake_event_loop, AppWindow, Cell,
    ComponentHandle, ConvertCounts, Duration, EventSender, FailChannelMsg, FailRow, Instant,
    PageKey, PathBuf, Rc, RefCell, RuntimeMode, SnapMessage, SnapRequestKind, State, Summary, VecModel,
    FAIL_REFRESH_MIN,
};
use super::ui_state::jobs;
use jchtools_ui::SnapPreferenceSave;
use slint::{Timer, TimerMode};

mod view;
#[cfg(test)]
pub(super) use view::MemoryView;
pub(super) use view::PumpView;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn window_drain_waits_for_plan_commit_even_when_its_reply_is_late() {
    use super::{run::initial_state, Event};
    use view::Effect;

    let (out, receiver) = control::event_channel();
    let mut state = initial_state();
    let task = PathBuf::from("本次计划");
    state.task = Some(task.clone());
    state.close_after = true;
    state.pending_selection = 1;
    let state = Rc::new(RefCell::new(state));
    let ui = MemoryView::default();
    let pump = UiPump::new(receiver, state.clone(), EventSender::new(out));

    pump.out.channel.try_send(Event::SelectionSaved(task.clone(), Some((1, false)), None)).unwrap();
    pump.run_with_clock(&ui, Instant::now);
    assert!(!ui.effects.borrow().contains(&Effect::Quit));
    assert!(state.borrow().close_after);

    ui.file_server_saving.set(true);
    pump.out.channel.try_send(Event::PlanRecomputed(task, Ok(0))).unwrap();
    pump.run_with_clock(&ui, Instant::now);
    assert!(!ui.effects.borrow().contains(&Effect::Quit));
    assert!(state.borrow().close_after);

    ui.file_server_saving.set(false);
    pump.run_with_clock(&ui, Instant::now);
    pump.run_with_clock(&ui, Instant::now);
    assert_eq!(ui.effects.borrow().iter().filter(|effect| **effect == Effect::Quit).count(), 1);
    assert!(!state.borrow().close_after);
}

/// 回包和界面状态变化立即唤醒；只有引擎裸通道和共享进度需要在任务运行时每拍读取。
pub(super) struct UiPump {
    pub(super) receiver: control::EventReceiver,
    pub(super) state: Rc<RefCell<State>>,
    /// 结果回传句柄：收尾与勾选保存后要重新发起计划页/就绪快照加载。
    pub(super) out: EventSender,
    /// 上次日志上屏时间：面板是 300 行整段重建，按时间预算限流（见 `LOG_REFRESH_MIN`）。
    log_refreshed: Cell<Instant>,
    /// 日志呈现是否落后于环形缓冲：面板不可见时只置脏（重建 300 行文本浪费），
    /// 打开后的下一次刷新按 state.logs 补齐，保持最新在上的 300 条记录。
    pub(super) log_dirty: Cell<bool>,
    /// 转换日志呈现是否落后于环形缓冲（S1-03）：CONVERTER_LOG 只置脏，由排空
    /// 尾部在转换页可见时统一重建——一批 N 条日志只做一次整段重排；收尾与
    /// 校验失败事件仍直接上屏保证立即可见。
    pub(super) convert_log_dirty: Cell<bool>,
    /// 失败列表当前页的上次自动刷新时间：运行中低频节流刷新（U-10，见 refresh_fail_list）。
    fail_refreshed: Cell<Instant>,
    /// 只有最新查询已返回（含读取失败）才允许轮询，手动翻页仍可递增代际。
    fail_completed_gen: Cell<u64>,
}

/// 300 行可选中文本的整段重排开销显著：运行中日志合批到 2Hz，避免连续重排挤占输入处理。
/// 进度与取消仍走原来的 100ms 刷新；任务收尾日志不等待此间隔。
const LOG_REFRESH_MIN: Duration = Duration::from_millis(500);
const RUN_REFRESH: Duration = Duration::from_millis(100);

#[derive(Default)]
struct PumpSchedule {
    maintenance_due: Cell<Option<Instant>>,
    codeagent_observing: Cell<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimerChange {
    StartProgress(Duration),
    StopProgress,
    StartMaintenance(Duration),
    StopMaintenance,
}

impl PumpSchedule {
    fn maintenance_fired(&self) {
        self.maintenance_due.set(None);
    }
}

/// 窗口会话持有驱动器；定时回调只持弱引用，不延长会话寿命。
pub(super) struct UiPumpDriver {
    pump: Rc<UiPump>,
    ui: slint::Weak<AppWindow>,
    progress: Timer,
    maintenance: Timer,
    schedule: PumpSchedule,
}

impl UiPumpDriver {
    pub(super) fn run(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.pump.run_scheduled(
            &ui,
            &self.schedule,
            Instant::now,
            || self.progress.running(),
            |change| self.apply_timer(change),
        );
    }

    fn apply_timer(self: &Rc<Self>, change: TimerChange) {
        let (timer, mode, delay) = match change {
            TimerChange::StartProgress(delay) => (&self.progress, TimerMode::Repeated, delay),
            TimerChange::StopProgress => return self.progress.stop(),
            TimerChange::StartMaintenance(delay) => {
                (&self.maintenance, TimerMode::SingleShot, delay)
            }
            TimerChange::StopMaintenance => return self.maintenance.stop(),
        };
        let driver = Rc::downgrade(self);
        timer.start(mode, delay, move || {
            if let Some(driver) = driver.upgrade() {
                if matches!(change, TimerChange::StartMaintenance(_)) {
                    driver.schedule.maintenance_fired();
                }
                driver.run();
            }
        });
    }
}

impl UiPump {
    pub(super) fn install(self: &Rc<Self>, ui: &AppWindow) -> Rc<UiPumpDriver> {
        let driver = Rc::new(UiPumpDriver {
            pump: self.clone(),
            ui: ui.as_weak(),
            progress: Timer::default(),
            maintenance: Timer::default(),
            schedule: PumpSchedule::default(),
        });
        ui.on_pump_state_changed(wake_event_loop);
        driver.run();
        driver
    }

    pub(super) fn new(
        receiver: control::EventReceiver,
        state: Rc<RefCell<State>>,
        out: EventSender,
    ) -> Self {
        let now = Instant::now();
        Self {
            receiver,
            state,
            out,
            // 首次刷新立即可做：减去最小间隔而不是从现在开始计时。
            log_refreshed: Cell::new(now.checked_sub(LOG_REFRESH_MIN).unwrap_or(now)),
            log_dirty: Cell::new(false),
            convert_log_dirty: Cell::new(false),
            fail_refreshed: Cell::new(now.checked_sub(FAIL_REFRESH_MIN).unwrap_or(now)),
            fail_completed_gen: Cell::new(0),
        }
    }
    fn next_maintenance(
        &self,
        ui: &impl PumpView,
        sharing_due: Option<Instant>,
    ) -> Option<Instant> {
        let log_due = (self.log_dirty.get() && self.active_log_visible(ui))
            .then(|| self.log_refreshed.get() + LOG_REFRESH_MIN);
        log_due.into_iter().chain(sharing_due).min()
    }

    /// 先按工具切换观察，再消费回包；定时器依据收尾后的忙态和最早待办调整。
    fn run_scheduled(
        &self,
        ui: &impl PumpView,
        schedule: &PumpSchedule,
        now: impl Fn() -> Instant,
        progress_running: impl FnOnce() -> bool,
        mut update_timer: impl FnMut(TimerChange),
    ) {
        let observing = ui.credential_page_visible();
        if schedule.codeagent_observing.replace(observing) != observing {
            ui.observe_codeagent(&self.state, observing);
        }

        self.run_with_clock(ui, &now);
        match (jobs::runtime(Some(ui), Some(&self.state.borrow())).is_some(), progress_running()) {
            (true, false) => update_timer(TimerChange::StartProgress(RUN_REFRESH)),
            (false, true) => update_timer(TimerChange::StopProgress),
            _ => {}
        }
        let sharing_due = ui.sharing_due(&self.state.borrow());
        let due = self.next_maintenance(ui, sharing_due);
        if schedule.maintenance_due.replace(due) != due {
            update_timer(if let Some(due) = due {
                TimerChange::StartMaintenance(due.saturating_duration_since(now()))
            } else {
                TimerChange::StopMaintenance
            });
        }
    }

    fn drain_batch(&self, ui: &impl PumpView) -> bool {
        let terminal = self.drain(ui);
        // 转换页不可见时保留脏标记，返回后按最新的环形缓冲一次补齐。
        if self.convert_log_dirty.get() && ui.get_active_page() == PageKey::MarkdownConverter {
            self.convert_log_dirty.set(false);
            ui.set_convert_log_text(log_panel_text(&self.state.borrow().convert_logs).into());
        }
        terminal
    }

    /// 一次刷新：排空事件 → 日志上屏 → 失败列表 → 实时指标。
    fn run_with_clock(&self, ui: &impl PumpView, now: impl Fn() -> Instant) {
        let closing = self.state.borrow().close_after;
        let terminal = self.drain_batch(ui);
        // 所有工具终态及初始化/保存收尾共用空闲补查边界；仍忙时保留意图。
        let refresh_readiness = !closing && !ui.stopping() && {
            let state = self.state.borrow();
            !state.close_after && state.convert_readiness_missed && !jobs::markdown_busy(ui, &state, false)
        };
        if refresh_readiness {
            self.state.borrow_mut().convert_readiness_missed = false;
            ui.check_markdown(&self.state, &self.out);
        }
        // 隐藏时只置脏：日志面板没实例化就不重建 300 行文本；面板可见（含从隐藏切回来）
        // 的下一次刷新按环形缓冲上屏，保证打开时看到的是最新 300 条。
        // 整段重排按时间预算限流：结果事件唤醒只让结果尽快上屏/更新指标，不放大日志重排成本；
        // 收尾事件例外——失败原因与最终统计的日志必须立刻可见。
        if self.log_dirty.get() && self.active_log_visible(ui) {
            let now = now();
            if terminal
                || now.saturating_duration_since(self.log_refreshed.get()) >= LOG_REFRESH_MIN
            {
                self.log_refreshed.set(now);
                self.log_dirty.set(false);
                ui.set_log_text(log_panel_text(&self.state.borrow().logs).into());
            }
        }
        self.apply_fail_messages(ui);
        self.apply_snap_messages(ui);
        ui.pump_codeagent(&self.state);
        apply_idle_directory_messages(ui, &self.state.borrow());
        self.refresh_fail_list(ui, now);
        self.refresh_runtime(ui);
        // 保存与依赖重算等事件没有专属退出动作；排空回执后按同一组在途事实收尾。
        if self.close_after_if_idle(ui) {
            ui.quit();
        }
    }
    fn active_log_visible(&self, ui: &impl PumpView) -> bool {
        let runtime = self.state.borrow().runtime;
        ui.get_active_page() == super::registry::page_key(super::wiring::runtime_tool(runtime))
            && log_panel_visible(ui)
    }

    pub(super) fn apply_snap_messages(&self, ui: &impl PumpView) {
        let messages: Vec<SnapMessage> = self
            .state
            .borrow()
            .snap_receiver
            .borrow_mut()
            .try_iter()
            .collect();
        for message in messages {
            match message {
                SnapMessage::Readiness(generation, result) => {
                    {
                        let mut state = self.state.borrow_mut();
                        if state.snap_generation != generation {
                            continue;
                        }
                        state.asset_checks.snap_pending = false;
                    }
                    match result {
                        Ok(()) => {
                            ui.set_snap_ready(true);
                            ui.set_snap_asset_status("OCR 组件已校验，可离线识别".into());
                            ui.set_snap_asset_detail("".into());
                        }
                        Err(error) => {
                            ui.set_snap_ready(false);
                            ui.set_snap_asset_status("OCR 组件未就绪，请前往设置修复".into());
                            ui.set_snap_asset_detail(error.into());
                        }
                    }
                }
                SnapMessage::Progress(generation, progress) => {
                    if self.state.borrow().snap_generation == generation {
                        ui.set_snap_progress(progress.into());
                    }
                }
                SnapMessage::Initialized(generation, result) => {
                    if self.state.borrow().snap_generation != generation {
                        continue;
                    }
                    self.state.borrow_mut().snap_init_cancel = None;
                    ui.set_snap_initializing(false);
                    match result {
                        Ok(()) => {
                            ui.set_snap_ready(true);
                            ui.set_snap_asset_status("组件初始化完成，可离线使用".into());
                            ui.set_snap_asset_detail("".into());
                            ui.set_snap_progress("".into());
                            if !ui.stopping() {
                                ui.ensure_snap(&self.state);
                            }
                        }
                        Err(error) => {
                            ui.set_snap_ready(false);
                            if error == "用户取消初始化" {
                                // U-06/S3-04：用户主动取消不是组件故障——中性状态行
                                // 提示即可，不写红色错误、不汇入「组件未就绪」详情。
                                ui.set_snap_asset_status("初始化已取消，可稍后前往设置重试".into());
                                ui.set_snap_asset_detail("".into());
                            } else {
                                ui.set_snap_asset_status("组件初始化未完成，请前往设置重试".into());
                                ui.set_snap_asset_detail(error.clone().into());
                                ui.set_snap_error(error.into());
                            }
                        }
                    }
                    if self.close_after_if_idle(ui) {
                        ui.quit();
                    }
                }
                SnapMessage::Service(result, kind) => {
                    let requested = kind != SnapRequestKind::Background;
                    let saving = ui.get_snap_copy_saving();
                    let copy_reply = saving && kind == SnapRequestKind::CopySave;
                    let copy_confirmation = saving
                        && kind == SnapRequestKind::Background
                        && ui.get_snap_copy_confirming();
                    let preference = ui.get_snap_preference_save();
                    let login_reply = preference == SnapPreferenceSave::Login && kind == SnapRequestKind::LoginSave;
                    let hotkey_reply = matches!(
                        (preference, kind),
                        (SnapPreferenceSave::Hotkey, SnapRequestKind::HotkeySave)
                            | (SnapPreferenceSave::ConfirmingHotkey, SnapRequestKind::Background),
                    );
                    if login_reply || hotkey_reply {
                        // 热键可能还在等托盘注册与落盘；只有保存回执接受后，心跳才可确认终态。
                        let pending = hotkey_reply && result.as_ref().is_ok_and(|value| {
                            value["ok"] == true && value["settings_pending"] == true
                        });
                        ui.set_snap_preference_save(if pending {
                            SnapPreferenceSave::ConfirmingHotkey
                        } else {
                            SnapPreferenceSave::Idle
                        });
                        ui.set_snap_request_pending(pending);
                    } else if requested && !saving && preference == SnapPreferenceSave::Idle {
                        ui.set_snap_request_pending(false);
                    }
                    match result {
                        Err(error) => {
                            ui.set_snap_connected(false);
                            ui.set_snap_model("unknown".into());
                            ui.set_snap_task("unknown".into());
                            ui.set_snap_hotkey_status("热键（待后台确认）".into());
                            ui.set_snap_copy_available(false);
                            if copy_reply || copy_confirmation {
                                ui.set_snap_copy_confirming(false);
                                ui.set_snap_request_pending(false);
                                ui.set_snap_copy_saving(false);
                                ui.set_snap_copy_settings_error(
                                    "图片复制设置保存结果未确认，请核对当前生效值".into(),
                                );
                            }
                            if error.starts_with("后台已从托盘退出") {
                                ui.set_snap_service_status(error.into());
                                ui.set_snap_error("".into());
                            } else {
                                ui.set_snap_service_status("后台服务未连接，请查看设置页".into());
                                ui.set_snap_error(if hotkey_reply {
                                    format!("截图识别热键保存结果未确认：{error}").into()
                                } else if login_reply {
                                    format!("登录启动设置保存结果未确认：{error}").into()
                                } else {
                                    error.into()
                                });
                            }
                        }
                        Ok(value) if value["ok"] != true => {
                            ui.set_snap_connected(true);
                            if copy_reply {
                                ui.set_snap_copy_confirming(false);
                                ui.set_snap_request_pending(false);
                                ui.set_snap_copy_saving(false);
                                ui.set_snap_copy_settings_error(
                                    value["copy_settings_error"]
                                        .as_str()
                                        .filter(|error| !error.is_empty())
                                        .or_else(|| value["error"].as_str())
                                        .unwrap_or("图片复制设置保存失败")
                                        .into(),
                                );
                            }
                            ui.set_snap_error(
                                value["error"].as_str().unwrap_or("截图服务拒绝请求").into(),
                            );
                            // 请求失败不等于断线；保留之前读出的设置和当前生效热键。
                        }
                        Ok(value) => {
                            let save_reply = copy_reply || copy_confirmation;
                            let pending = value["settings_pending"] == true;
                            let copy_error = value["copy_settings_error"]
                                .as_str()
                                .filter(|error| !error.is_empty());
                            self.apply_snap_service_state(
                                ui,
                                &value,
                                requested,
                                !saving || (save_reply && !pending && copy_error.is_none()),
                            );
                            if save_reply {
                                // 旧轮询不能确认新请求；收到保存回执后才等待轮询终态。
                                ui.set_snap_copy_confirming(pending);
                                ui.set_snap_request_pending(pending);
                                if !pending {
                                    ui.set_snap_copy_saving(false);
                                    if let Some(error) = copy_error {
                                        ui.set_snap_copy_settings_error(error.into());
                                    } else {
                                        ui.set_snap_copy_hotkey_draft(ui.get_snap_copy_hotkey());
                                        ui.set_snap_max_image_kb_draft(ui.get_snap_max_image_kb());
                                        ui.set_snap_copy_settings_error("".into());
                                    }
                                }
                            } else if !saving {
                                if let Some(error) = copy_error {
                                    ui.set_snap_copy_settings_error(error.into());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// 任务库就绪通知与任务终态共用入口；同一任务的迟到通知不重置当前页。
    pub(super) fn associate_extract_task(&self, ui: &impl PumpView, path: PathBuf) -> bool {
        {
            let mut state = self.state.borrow_mut();
            if state.extract_task.as_ref() == Some(&path) {
                return false;
            }
            state.extract_task = Some(path);
            state.fail_page = 0;
            state.fail_requested_page = 0;
            state.fail_page_starts = vec![0];
            state.fail_gen += 1;
        }
        ui.set_fail_ready(false);
        ui.set_fail_rows(Rc::new(VecModel::from(Vec::<FailRow>::new())).into());
        ui.set_fail_total(0);
        ui.set_fail_prev_enabled(false);
        ui.set_fail_next_enabled(false);
        if ui.get_active_page() == PageKey::Extract && ui.get_panel() == 2 {
            ui.set_fail_page_label("加载中…".into());
            ui.request_fail_page(&self.state, 0);
        } else {
            ui.set_fail_page_label("进入失败列表后加载…".into());
        }
        true
    }

    /// 排空失败列表专用通道：任务库就绪通知与分页结果（U-10）。
    /// 迟到的结果按请求代际与当前解压任务整体丢弃，与计划页事件同一口径。
    pub(super) fn apply_fail_messages(&self, ui: &impl PumpView) {
        let messages: Vec<FailChannelMsg> = self
            .state
            .borrow()
            .fail_receiver
            .borrow_mut()
            .try_iter()
            .collect();
        for message in messages {
            match message {
                FailChannelMsg::TaskFound(path, generation) => {
                    // 用户已发起新任务或流程已结束，丢弃过期通知。
                    if self.state.borrow().extract_generation != generation {
                        continue;
                    }
                    self.associate_extract_task(ui, path);
                }
                FailChannelMsg::Page(fail) => {
                    let accepted = {
                        let s = self.state.borrow();
                        s.extract_task.as_ref() == Some(&fail.task) && s.fail_gen == fail.generation
                    };
                    if !accepted {
                        continue;
                    }
                    self.fail_completed_gen.set(fail.generation);
                    if let Some(error) = fail.error {
                        // 分页故障仅属于失败明细，不覆盖当前任务的错误或终态。
                        ui.set_fail_page_label(format!("失败明细读取失败：{error}").into());
                        // 取数失败按当前页恢复翻页按钮，避免永久中间态（与计划页同口径）。
                        let (page, page_count) = {
                            let s = self.state.borrow();
                            (s.fail_page, s.fail_page_starts.len())
                        };
                        ui.set_fail_prev_enabled(page > 0);
                        ui.set_fail_next_enabled(page + 1 < page_count);
                        continue;
                    }
                    {
                        let mut s = self.state.borrow_mut();
                        s.fail_page = fail.page;
                        if fail.has_more && s.fail_page_starts.len() <= fail.page + 1 {
                            s.fail_page_starts.push(fail.last_id);
                        }
                    }
                    let rows = fail
                        .items
                        .into_iter()
                        .map(|item| FailRow {
                            stage: item.stage.into(),
                            source: item.source.into(),
                            reason: item.reason.into(),
                            target: item.target.into(),
                        })
                        .collect::<Vec<_>>();
                    ui.set_fail_rows(Rc::new(VecModel::from(rows)).into());
                    if !ui.get_fail_ready() {
                        ui.set_fail_ready(true);
                    }
                    // 总数为显示用途，超出 i32 的极端值饱和显示即可。
                    ui.set_fail_total(i32::try_from(fail.total).unwrap_or(i32::MAX));
                    ui.set_fail_prev_enabled(fail.page > 0);
                    ui.set_fail_next_enabled(fail.has_more);
                    ui.set_fail_page_label(
                        format!("第 {} 页 · 每页最多 100 项", fail.page + 1).into(),
                    );
                }
            }
        }
    }
    /// 运行中自动刷新失败列表当前页（U-10「运行中可查看已经发生的失败」）：
    /// 只在解压任务运行且失败列表面板可见时按低频节流发起；空闲与其他页面不取数。
    fn refresh_fail_list(&self, ui: &impl PumpView, now: impl FnOnce() -> Instant) {
        if ui.get_active_page() != PageKey::Extract || ui.get_panel() != 2 {
            return;
        }
        let (can_refresh, page) = {
            let s = self.state.borrow();
            if s.extract_task.is_none() {
                return;
            }
            let can_refresh = ui.get_busy()
                && s.runtime == RuntimeMode::Extract
                && s.fail_gen == self.fail_completed_gen.get();
            (can_refresh, s.fail_requested_page)
        };
        if ui.get_fail_page_label() == "进入失败列表后加载…" {
            ui.set_fail_page_label("加载中…".into());
            ui.request_fail_page(&self.state, page);
            return;
        }
        if !can_refresh {
            return;
        }
        let now = now();
        if now.saturating_duration_since(self.fail_refreshed.get()) < FAIL_REFRESH_MIN {
            return;
        }
        self.fail_refreshed.set(now);
        ui.request_fail_page(&self.state, page);
    }
    /// 独立借用下的日志上屏：写环形缓冲并标脏。仅限 borrow_mut 只服务日志的
    /// 调用点；与其他字段共用同一借用的收尾分支不得使用（会扩大借用存活范围）。
    pub(super) fn push_log(&self, text: String) {
        let mut s = self.state.borrow_mut();
        push_event_log(&mut s.logs, text);
        self.log_dirty.set(true);
    }

    /// SnapMessage::Service 的 Ok 分支：按服务状态快照上屏连接/模型/任务/热键/
    /// 自启动，退出广播时取消全部共享任务（`exiting` 只求值一次，纯读无副作用），
    /// 并按 C'-2 口径维护错误文本。
    fn apply_snap_service_state(
        &self,
        ui: &impl PumpView,
        value: &serde_json::Value,
        requested: bool,
        update_copy_drafts: bool,
    ) {
        let exiting = value["exiting"] == true;
        if exiting {
            self.state.borrow().cancel_all_running();
        }
        ui.set_snap_connected(true);
        ui.set_snap_service_status(
            if exiting {
                "正在等待任务安全结束，随后退出后台"
            } else {
                "后台已连接 · 托盘独立运行"
            }
            .into(),
        );
        ui.set_snap_model(value["model"].as_str().unwrap_or("uninitialized").into());
        ui.set_snap_task(value["task"].as_str().unwrap_or("idle").into());
        ui.set_snap_copy_available(!exiting && value["copy_available"] == true);
        // 生效值始终来自后台；等待或失败只阻止草稿被覆盖。
        if let Some(hotkey) = value["copy_hotkey"].as_str() {
            if update_copy_drafts
                && !ui.get_snap_copy_recording()
                && ui.get_snap_copy_hotkey_draft() == ui.get_snap_copy_hotkey()
            {
                ui.set_snap_copy_hotkey_draft(hotkey.into());
            }
            ui.set_snap_copy_hotkey(hotkey.into());
        }
        if let Some(bytes) = value["max_image_bytes"]
            .as_u64()
            .and_then(|bytes| usize::try_from(bytes).ok())
            .filter(|bytes| *bytes > 0)
        {
            let kb = super::snap_ocr::format_copy_kb(bytes);
            if update_copy_drafts && ui.get_snap_max_image_kb_draft() == ui.get_snap_max_image_kb()
            {
                ui.set_snap_max_image_kb_draft(kb.as_str().into());
            }
            ui.set_snap_max_image_kb(kb.into());
        }
        let hotkey = value["hotkey"].as_str();
        let hotkey_status = if exiting {
            "热键（后台退出中）"
        } else {
            match (hotkey, value["hotkey_available"].as_bool()) {
                (Some(_), Some(true)) => "当前生效热键",
                (Some(_), Some(false)) => "已配置热键（当前不可用）",
                // 旧版协议只返回设置值，不能确认是否注册。
                _ => "热键（注册状态未知）",
            }
        };
        ui.set_snap_hotkey_status(hotkey_status.into());
        if let Some(hotkey) = hotkey {
            if !ui.get_snap_recording() && ui.get_snap_hotkey_draft() == ui.get_snap_hotkey() {
                ui.set_snap_hotkey_draft(hotkey.into());
            }
            ui.set_snap_hotkey(hotkey.into());
        }
        if let Some(autostart) = value["autostart"].as_bool() {
            if ui.get_snap_autostart_draft() == ui.get_snap_autostart() {
                ui.set_snap_autostart_draft(autostart);
            }
            ui.set_snap_autostart(autostart);
        }
        if requested
            || value["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        {
            ui.set_snap_error(value["error"].as_str().unwrap_or("").into());
        } else if !ui.get_snap_error().is_empty() {
            // C'-2：纯轮询收到正常状态（ok 且无错误）时清除旧错误文本
            //（如识别中的「正在识别」）；只在当前非空时写，避免每 2 秒
            // 空写引发无谓的界面刷新。
            ui.set_snap_error("".into());
        }
    }

    /// CONVERTER_PREFLIGHT 分支（自 apply_converter_status 抽出）：接受代际 → 消费
    /// options → 忙/关窗仲裁 → launch_markdown_conversion 或复位 cancel → 错误上屏
    /// → close_after 补查。状态借用与副作用顺序原样保留。
    fn apply_converter_preflight(&self, ui: &impl PumpView, rest: &str) {
        let mut fields = rest.splitn(3, '|');
        let generation = fields.next().and_then(|value| value.parse::<u64>().ok());
        let ok = fields.next() == Some("1");
        let message = fields.next().unwrap_or_default().to_string();
        let accepted = generation.is_some_and(|generation| {
            let s = self.state.borrow();
            s.convert_preparing && s.convert_preflight_generation == generation
        });
        if accepted {
            let (options, cancelled) = {
                let mut s = self.state.borrow_mut();
                s.convert_preparing = false;
                let cancelled = s.convert_cancel.as_ref().is_some_and(|flag| {
                    flag.load(std::sync::atomic::Ordering::Acquire)
                });
                (s.convert_pending_options.take(), cancelled)
            };
            ui.set_convert_preparing(false);
            if cancelled {
                self.state.borrow_mut().convert_cancel = None;
                ui.set_convert_status("检查已取消，可稍后重试".into());
            } else if ok {
                if let Some(options) = options {
                    let (closing, busy) = {
                        let state = self.state.borrow();
                        (state.close_after || ui.stopping(), jobs::markdown_busy(ui, &state, true))
                    };
                    if closing || ui.get_confirm_kind() == 4 || busy {
                        self.state.borrow_mut().convert_cancel = None;
                        ui.set_convert_status(
                            if closing {
                                "正在等待其他任务安全结束，随后关闭"
                            } else {
                                "其他任务或组件操作仍在进行；启动检查已通过，请稍后重新开始"
                            }
                            .into(),
                        );
                    } else {
                        ui.launch_markdown(&self.state, &self.out, options);
                    }
                } else {
                    self.state.borrow_mut().convert_cancel = None;
                }
            } else {
                self.state.borrow_mut().convert_cancel = None;
                if message == "用户取消检查" {
                    ui.set_convert_status("检查已取消，可稍后重试".into());
                } else {
                    ui.set_convert_status("开始前检查失败，请修正后重试".into());
                    ui.set_convert_start_error(message.as_str().into());
                    if ui.get_active_page() == PageKey::MarkdownConverter {
                        ui.set_error_text(message.into());
                    } else {
                        ui.set_convert_detail_text(message.into());
                        ui.set_convert_detail_open(false);
                    }
                }
            }
            if self.close_after_if_idle(ui) {
                ui.quit();
            }
        }
    }

    /// CONVERTER_FILE_FINISHED 分支（自 apply_converter_status 抽出）：解析单文件
    /// 终态并推进计数与日志。副作用顺序原样保留。
    fn apply_converter_file_finished(&self, ui: &impl PumpView, rest: &str) {
        let mut fields = rest.splitn(5, '|');
        let partial = fields.next() == Some("1");
        let success = fields.next() == Some("1");
        let fast = fields.next() == Some("1");
        let relative = fields.next().unwrap_or_default();
        let message = fields.next().unwrap_or_default();
        let detail = format!(
            "{}：{}{}",
            if partial {
                "部分提取"
            } else if fast {
                "快速提取"
            } else if success {
                "已完成"
            } else {
                "失败"
            },
            relative,
            if message.is_empty() {
                String::new()
            } else {
                format!(" · {message}")
            }
        );
        // 该文件已结束：周期刷新不再把它当作「正在处理」，改报运行耗时。
        {
            let mut s = self.state.borrow_mut();
            s.convert_current.clear();
            let counts = &mut s.convert_counts;
            counts.file_deadline = None;
            counts.completed += 1;
            if partial {
                counts.partial += 1;
            } else if fast {
                counts.fast += 1;
            } else if success {
                counts.success += 1;
            } else {
                counts.failed += 1;
            }
            ui.set_convert_progress(counts.progress());
            ui.set_convert_progress_note(counts.note().into());
        }
        ui.set_convert_metrics(detail.clone().into());
        if !success || partial || fast {
            let mut state = self.state.borrow_mut();
            push_event_log(&mut state.convert_logs, detail);
            self.convert_log_dirty.set(true);
        }
    }

    /// Event::Status 中 CONVERTER_* 协议前缀的解码与上屏（转 Markdown 页专属）；
    /// 命中任一前缀返回 true。前缀互斥，各分支按序执行副作用。
    pub(super) fn apply_converter_status(&self, ui: &impl PumpView, text: &str) -> bool {
        if let Some(log) = text.strip_prefix("CONVERTER_LOG|") {
            let mut s = self.state.borrow_mut();
            push_event_log(&mut s.convert_logs, log.to_string());
            // S1-03：与通用日志的 log_dirty 同口径——只置脏，由排空尾部按面板
            // 可见性统一重建上屏，一批 N 条日志只做一次整段重排。
            self.convert_log_dirty.set(true);
        } else if let Some(rest) = text.strip_prefix("CONVERTER_PREFLIGHT|") {
            self.apply_converter_preflight(ui, rest);
        } else if let Some(rest) = text.strip_prefix("CONVERTER_READINESS|") {
            let mut fields = rest.splitn(3, '|');
            let generation = fields.next().and_then(|value| value.parse::<u64>().ok());
            let ready = fields.next() == Some("1");
            let message = fields.next().unwrap_or_default();
            let current = generation.is_some_and(|generation| {
                let mut s = self.state.borrow_mut();
                let tracked = s
                    .asset_checks
                    .convert_pending
                    .iter_mut()
                    .find(|request| **request == Some(generation));
                let active = if let Some(request) = tracked {
                    *request = None;
                    s.asset_checks.convert_active == Some(generation)
                } else {
                    s.convert_readiness_generation == generation
                        && s.asset_checks.convert_active.is_none()
                };
                active && s.convert_init_cancel.is_none()
            });
            if current && ui.get_busy() {
                // S1-05：当前代就绪结果在任务运行中无法上屏——标记「结果被错过」，
                // 由任务终态（DONE/FAIL 收尾）补查一次，避免页面长期停留过期状态。
                self.state.borrow_mut().convert_readiness_missed = true;
            }
            if current && !ui.get_busy() {
                ui.set_convert_ready(ready);
                if ready {
                    ui.set_convert_detail_text("".into());
                    ui.set_convert_detail_open(false);
                } else if !message.is_empty() {
                    ui.set_convert_detail_text(message.into());
                    ui.set_convert_detail_open(false);
                }
                ui.set_convert_status(
                    if ready {
                        "已安装组件就绪，可离线使用"
                    } else {
                        "组件未就绪，请前往设置检查基础资产或下载音频资产"
                    }
                    .into(),
                );
            }
        } else if let Some(rest) = text.strip_prefix("CONVERTER_SCAN|") {
            if let Some((phase, count)) = rest.split_once('|') {
                if let Ok(discovered) = count.parse::<usize>() {
                    self.state.borrow_mut().convert_counts.scanning =
                        Some((phase == "1", discovered));
                    ui.set_convert_progress(-1.0);
                    ui.set_convert_progress_note("".into());
                }
            }
        } else if let Some(rest) = text.strip_prefix("CONVERTER_STARTED|") {
            if let Ok(total) = rest.parse::<usize>() {
                let mut s = self.state.borrow_mut();
                s.convert_counts = ConvertCounts {
                    total: Some(total),
                    ..ConvertCounts::default()
                };
                ui.set_convert_progress(s.convert_counts.progress());
                ui.set_convert_progress_note(s.convert_counts.note().into());
                ui.set_convert_metrics(format!("待处理 {total} 个文件").into());
            }
        } else if let Some(rest) = text.strip_prefix("CONVERTER_FILE_STARTED|") {
            let mut fields = rest.splitn(4, '|');
            let index = fields.next().and_then(|v| v.parse::<usize>().ok());
            let total = fields.next().and_then(|v| v.parse::<usize>().ok());
            let timeout = fields.next().and_then(|v| v.parse::<u64>().ok());
            let relative = fields.next().unwrap_or_default();
            if let (Some(index), Some(total)) = (index, total) {
                let mut s = self.state.borrow_mut();
                let counts = &mut s.convert_counts;
                counts.total = Some(total);
                counts.file_deadline = timeout.and_then(|secs| {
                    std::time::Instant::now().checked_add(std::time::Duration::from_secs(secs))
                });
                counts.completed = index.saturating_sub(1);
                // index 已包含扫描期终态（已有结果、重名跳过和扫描失败）。
                counts.skipped = counts
                    .completed
                    .saturating_sub(counts.success + counts.partial + counts.fast + counts.failed);
                ui.set_convert_progress(counts.progress());
                ui.set_convert_progress_note(counts.note().into());
                relative.clone_into(&mut s.convert_current);
                ui.set_convert_metrics(format!("正在处理 {relative}").into());
            }
        } else if let Some(rest) = text.strip_prefix("CONVERTER_FILE_UNCONFIRMED|") {
            if let Some((relative, reason)) = rest.split_once('|') {
                let detail = format!("结果未确认：{relative} · {reason}；未提交输出");
                let mut state = self.state.borrow_mut();
                state.convert_current.clear();
                state.convert_counts.file_deadline = None;
                push_event_log(&mut state.convert_logs, detail);
                self.convert_log_dirty.set(true);
            }
        } else if let Some(relative) = text.strip_prefix("CONVERTER_FILE_CANCELLED|") {
            let detail = format!("已取消：{relative}；未完成结果不提交");
            ui.set_convert_metrics(detail.clone().into());
            let mut state = self.state.borrow_mut();
            state.convert_current.clear();
            state.convert_counts.file_deadline = None;
            push_event_log(&mut state.convert_logs, detail);
            self.convert_log_dirty.set(true);
        } else if let Some(rest) = text.strip_prefix("CONVERTER_FILE_FINISHED|") {
            self.apply_converter_file_finished(ui, rest);
        } else {
            return false;
        }
        true
    }

    /// SETTINGS_LOADED（启动快照）与 SETTINGS_READY（设置操作收尾）共用的上屏。
    /// `terminal` 为真表示这是设置操作自己的终态：清掉该操作置起的保存/初始化
    /// 标志，且仅在没有任何运行中任务/前置检查/截图初始化时消费 close_after
    /// （U-09/S1-01：任务运行中到达的收尾事件不得提前退出事件循环，关闭由任务
    /// 终态统一完成，镜像 on_close_requested 的守卫口径）；为假（启动快照）时
    /// 两者都不碰——迟到快照不得抹掉运行中的初始化状态。
    pub(super) fn apply_settings_snapshot(
        &self,
        ui: &impl PumpView,
        payload: &str,
        terminal: bool,
    ) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
            return;
        };
        let runtime = value["runtime_root"].as_str().map(std::path::Path::new);
        {
            let mut state = self.state.borrow_mut();
            if state.asset_checks.root.as_deref() != runtime {
                state.asset_checks.root = runtime.map(std::sync::Arc::from);
                state.convert_readiness_generation =
                    state.convert_readiness_generation.wrapping_add(1);
                state.asset_checks.convert_pending = [None; 2];
                state.asset_checks.convert_active = None;
                if state.asset_checks.snap_pending {
                    state.snap_generation = state.snap_generation.wrapping_add(1);
                    state.asset_checks.snap_pending = false;
                }
                ui.set_convert_ready(false);
                ui.set_snap_ready(false);
            }
        }
        ui.set_settings_loaded(true);
        ui.set_settings_load_failed(false);
        if value.get("document_status").is_some() {
            self.apply_settings_features(ui, &value);
        }
        let active = value["active"].as_str().unwrap_or_default();
        ui.set_convert_runtime_dir(active.into());
        ui.set_convert_runtime_confirmed(!active.is_empty());
        ui.set_settings_status(
            value["status"]
                .as_str()
                .unwrap_or(if active.is_empty() {
                    "未找到共享运行目录，请使用安装包修复或重装"
                } else {
                    ""
                })
                .into(),
        );
        if let Some(warning) = value["migration_warning"].as_str() {
            // 旧来源仍可用不等于迁移已保存，不能显示为迁移成功。
            ui.set_settings_status(warning.into());
        }
        if terminal {
            ui.set_settings_audio_failed(false);
            ui.set_convert_runtime_saving(false);
            ui.set_convert_initializing(false);
            self.state.borrow_mut().convert_init_cancel = None;
        }
        ui.restore_settings(&self.state, &self.out);
        if terminal {
            // 设置操作自身的标志已在上面清理；统一守卫仍会等待其它任务、转换预检/
            // 初始化及截图初始化完成后再消费 close_after。
            if self.close_after_if_idle(ui) {
                ui.quit();
            }
        }
    }

    /// 仅在所有 GUI 管理的操作均空闲后消费已确认的关闭请求。
    pub(super) fn close_after_if_idle(&self, ui: &impl PumpView) -> bool {
        super::ui_state::take_close_after_if_idle(ui, &self.state)
    }
}

/// 摘要上屏：任务收尾与失败重载共用（失败重载的摘要与计划页取自同一次后台开库）。
pub(super) fn apply_summary(ui: &impl PumpView, state: &mut State, summary: &Summary) {
    ui.set_summary(organizer_summary(summary).into());
    // 计数为显示用途，超出 i32 的极端值饱和显示即可。
    ui.set_plan_delete_count(i32::try_from(summary.planned_delete).unwrap_or(i32::MAX));
    ui.set_plan_move_count(i32::try_from(summary.planned_move).unwrap_or(i32::MAX));
    ui.set_plan_git_count(i32::try_from(summary.planned_git).unwrap_or(i32::MAX));
    ui.set_plan_empty_count(i32::try_from(summary.planned_empty).unwrap_or(i32::MAX));
    ui.set_metrics(
        format!(
            "扫描 {} 个文件 · 错误 {} 项 · 已永久删除 {} 项",
            summary.scanned, summary.errors, summary.deleted
        )
        .into(),
    );
    state.planned = summary.planned_delete + summary.planned_move + summary.planned_empty;
}
