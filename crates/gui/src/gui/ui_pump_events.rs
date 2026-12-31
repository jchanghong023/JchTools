//! 界面事件泵的事件排空骨架与核心任务事件（Status/Log/Ready/Done/Failed）及 finish_task 收尾；
//! 计划页/设置协议/解压/MD·转换/Git 终态与实时指标处理器分置 ui_pump_events_* 子模块（自 gui.rs 拆分）。
use super::ui_pump::PumpView;
use super::{
    apply_summary, push_event_log, reload_after_failed, Event, PageKey, PathBuf, PlanQuery, PlanRow,
    Rc, RuntimeMode, Summary, UiPump, VecModel,
};

impl UiPump {
    /// 排空一批事件；返回是否处理过任务收尾，供日志刷新决定是否跳过节流。
    pub(super) fn drain(&self, ui: &impl PumpView) -> bool {
        const BATCH: usize = 256;
        let mut terminal = false;
        let mut processed = 0;
        // 一轮回调返回后才会绘制，同一轮里只有最后一条状态文案会被看到：逐条 set_status
        // 只是把同一个标签反复标记重绘。暂停态丢弃的判断仍按事件原位置求值（语义不变）；
        // 自带收尾文案的事件（Ready/Done、Failed、ExtractDone）处理前清空缓冲，
        // 保证「后写的收尾文案覆盖先写的状态」与逐条写入时一致。
        let mut pending_status: Option<String> = None;
        for event in self.receiver.try_iter().take(BATCH) {
            processed += 1;
            let completed_runtime = match &event {
                Event::Ready(..) | Event::Done(..) => Some(RuntimeMode::Organizer),
                Event::ExtractDone(..) | Event::ExtractStopped { .. } => Some(RuntimeMode::Extract),
                Event::MdDone(_) => Some(RuntimeMode::Md),
                Event::GitDone(_) => Some(RuntimeMode::Git),
                Event::Failed(_) | Event::Cancelled(_) => Some(self.state.borrow().runtime),
                _ => None,
            };
            match event {
                Event::Status(text) => {
                    if let Some(rest) = text.strip_prefix("SETTINGS_PROGRESS|") {
                        let Some((generation, message)) = rest.split_once('|') else {
                            continue;
                        };
                        if generation.parse::<u64>().ok()
                            == Some(self.state.borrow().settings_generation)
                            && (ui.get_convert_initializing() || !ui.get_settings_loaded())
                        {
                            ui.set_settings_status(message.into());
                        }
                        continue;
                    }

                    if self.apply_converter_status(ui, &text) {
                        continue;
                    }
                    if !ui.get_paused() {
                        pending_status = Some(text);
                    }
                }
                Event::Log(text) => self.push_log(text),
                Event::Ready(path, summary) => {
                    pending_status = None;
                    terminal = true;
                    self.finish_task(ui, path, &summary, true);
                }
                Event::Done(path, summary) => {
                    pending_status = None;
                    terminal = true;
                    self.finish_task(ui, path, &summary, false);
                }
                Event::Failed(error) => {
                    pending_status = None;
                    terminal = true;
                    self.handle_failed(ui, &error, false);
                }
                Event::Cancelled(reason) => {
                    pending_status = None;
                    terminal = true;
                    self.handle_failed(ui, &reason, true);
                }
                Event::SelectionSaved(path, _saved, error) => {
                    self.handle_selection_saved(ui, path, error);
                }
                Event::PlanRecomputed(path, result) => {
                    self.handle_plan_recomputed(ui, path, result);
                }
                Event::PlanPage(path, actions, page, gen, filter, state_gen, snapshot) => {
                    self.handle_plan_page(
                        ui,
                        path,
                        actions,
                        page,
                        gen,
                        filter.as_deref(),
                        state_gen,
                        snapshot.as_ref(),
                    );
                }
                Event::PlanState(path, gen, snapshot) => {
                    self.handle_plan_state(ui, &path, gen, snapshot.as_ref());
                }
                Event::Notice(text) => {
                    if self.apply_notice_settings_protocol(ui, &text) {
                        continue;
                    }
                    ui.set_notice_text(text.into());
                }
                // Error 更新错误文案。
                // 计划筛选曾乐观置「加载中…」：失败必须恢复分页控件（见
                // restore_plan_controls_after_error），避免永久中间态。
                Event::Error(text) => {
                    if self.apply_error_settings_protocol(ui, &text) {
                        continue;
                    }
                    ui.set_error_text(text.into());
                    self.restore_plan_controls_after_error(ui);
                }
                Event::PlanLoadFailed(text, gen, filter) => {
                    self.handle_plan_load_failed(ui, text, gen, filter.as_deref());
                }
                Event::ExtractCount(generation, count) => {
                    self.handle_extract_count(ui, generation, count);
                }
                Event::ExtractCountProgress { generation, scanned } => {
                    self.handle_extract_count_progress(ui, generation, scanned);
                }
                Event::ExtractStopped {
                    path,
                    summary,
                    reason,
                    cancelled,
                } => {
                    pending_status = None;
                    terminal = true;
                    self.finish_stopped_extract(ui, path, summary.as_ref(), &reason, cancelled);
                }
                Event::ExtractDone(path, summary) => {
                    pending_status = None;
                    terminal = true;
                    self.finish_extract_task(ui, path, &summary);
                }
                Event::MdNeedsConfirm(text) => {
                    pending_status = None;
                    terminal = true;
                    self.finish_md_confirm(ui, text);
                }
                Event::MdDone(text) => {
                    pending_status = None;
                    if self.apply_converter_terminal(ui, &text) {
                        if ui.get_active_page() != PageKey::MarkdownConverter {
                            ui.set_task_feedback(
                                format!("转 Markdown：{}", ui.get_convert_status()).into(),
                            );
                            // 转换有独立日志和指标，不把当前页共享字段写入转换历史。
                            super::wiring::restore_after_background_task(
                                ui,
                                &self.state.borrow(),
                                super::Tool::MarkdownConverter,
                                &self.out,
                            );
                            self.log_dirty.set(false);
                        }
                        continue;
                    }
                    terminal = true;
                    self.finish_md_task(ui, text);
                }
                Event::GitDone(text) => {
                    pending_status = None;
                    terminal = true;
                    self.finish_git_task(ui, text);
                }
            }
            if let Some(runtime) = completed_runtime {
                super::wiring::record_file_terminal(ui, &mut self.state.borrow_mut(), runtime, &self.out);
                self.log_dirty.set(false);
            }
        }
        if let Some(text) = pending_status {
            ui.set_status(text.into());
        }
        // 本次结果唤醒可能已被合并；即使已不忙，也要接着排空剩余消息。
        if processed == BATCH {
            ui.wake();
        }
        terminal
    }
    /// Event::Failed 终态收尾（自 drain 抽出，与 finish_* 家族对齐）：取消识别、
    /// 五字段清态、失败/取消双文案、计划与失败列表刷新及 close_after 补查。
    /// 语句顺序与借用范围（reload_after_failed 前的借用释放）原样保留。
    fn handle_failed(&self, ui: &impl PumpView, error: &str, cancelled: bool) {
        let runtime = self.state.borrow().runtime;
        match runtime {
            RuntimeMode::Md if !cancelled => {
                self.fail_md_task(ui, error);
                return;
            }
            RuntimeMode::Extract => {
                let task = self.state.borrow().extract_task.clone();
                self.finish_stopped_extract(ui, task, None, error, cancelled);
                return;
            }
            _ => {}
        }
        // 只有目录整理分析阶段可确定为只读；迟到的取消请求不能改写真实故障。
        let read_only_analysis = runtime == RuntimeMode::Organizer && !self.state.borrow().applying;
        {
            let mut s = self.state.borrow_mut();
            // Git 启动预检失败转 Failed 时，同样把共享终态定格到界面，避免残留“扫描”。
            let git_terminal = if s.runtime == RuntimeMode::Git {
                s.git_shared.take().map(|shared| {
                    let state_text = shared.state.lock().ok().map(|value| value.clone());
                    let phase_text = shared.stage.lock().ok().map(|value| value.clone());
                    (state_text, phase_text)
                })
            } else {
                s.git_shared = None;
                None
            };
            if let Some((state_text, phase_text)) = git_terminal {
                if let Some(state_text) = state_text.filter(|value| !value.is_empty()) {
                    ui.set_git_state(state_text.into());
                }
                if let Some(phase_text) = phase_text.filter(|value| !value.is_empty()) {
                    ui.set_git_stage(phase_text.into());
                }
            }
            s.control = None;
            s.extracting = false;
            s.runtime = RuntimeMode::Organizer;
            s.md_pending = None;
            push_event_log(&mut s.logs, error.to_string());
            self.log_dirty.set(true);
        }
        ui.set_busy(false);
        // 就绪与勾选可编辑性由紧随其后的计划快照按库真值给出（界面线程不开库）；
        // 收尾期间先按不可执行处理，避免凭运行前的陈旧值放行（fail-closed）。
        ui.set_ready(false);
        ui.set_plan_editable(false);
        ui.set_paused(false);
        if cancelled {
            ui.set_notice_text(error.into());
            ui.set_status("任务已取消；已完成的操作不会自动回滚，详情见进度与日志".into());
        } else {
            ui.set_error_text(error.into());
            ui.set_status(
                if read_only_analysis {
                    "任务已停止：未修改任何文件，详情见进度与日志"
                } else {
                    "任务已停止，详情见进度与日志"
                }
                .into(),
            );
        }
        ui.set_progress(-1.0);
        ui.set_progress_note("".into());
        // 失败/取消后计划与摘要可能已部分变化：从任务库重载摘要与当前计划页
        // （同一次后台开库），避免界面停留在失败前的旧数据。
        // task 提取的借用安全见 reload_after_failed 注释。
        if runtime == RuntimeMode::Organizer {
            reload_after_failed(ui, &self.state, &self.out);
        }
        if self.close_after_if_idle(ui) {
            ui.quit();
        }
    }
    /// Event::Error 的计划页恢复段（自 drain 抽出）：有任务且空闲时按当前状态
    /// 恢复分页控件与页码标签，避免筛选失败后的永久中间态。
    fn restore_plan_controls_after_error(&self, ui: &impl PumpView) {
        if ui.get_has_task() && !ui.get_busy() {
            let s = self.state.borrow();
            let page = s.page;
            ui.set_plan_prev_enabled(page > 0);
            ui.set_plan_next_enabled(page + 1 < s.page_starts.len());
            ui.set_plan_page_label(format!("第 {} 页 · 每页最多 100 条", page + 1).into());
        }
    }
    /// Ready/Done 收尾：清运行态、上屏摘要与收尾文案，再让计划 worker 取回页面与就绪快照。
    /// 就绪与勾选可编辑性等快照落地后按任务库真值给出（界面线程不开库，H-02）；这里先按
    /// 「不可执行」上屏（fail-closed，不凭任务收尾前的陈旧值放行），收尾文案则按事件类型——
    /// 分析结束与整理结束是事件自身的确定性结论，不依赖库读取（C-11 如实展示）。
    pub(super) fn finish_task(
        &self,
        ui: &impl PumpView,
        path: PathBuf,
        summary: &Summary,
        analysis: bool,
    ) {
        // 新计划一律回到「全部」筛选：沿用上一任务的筛选可能恰好计数为 0，
        // 造成「空列表 + 高亮禁用胶囊」的死角。
        let (filter, organizer_visible) = {
            let mut s = self.state.borrow_mut();
            s.task = Some(path.clone());
            if analysis {
                s.organizer_task_revision = s.organizer_analysis_revision;
                s.plan_recompute_failed = false;
            }
            s.plan_page_pending = true;
            s.page = 0;
            s.page_starts = vec![0];
            s.control = None;
            s.applying = false;
            s.extracting = false;
            s.plan_filter = None;
            apply_summary(ui, &mut s, summary);
            (None, ui.get_active_page() == PageKey::Organizer)
        };
        ui.set_busy(false);
        ui.set_paused(false);
        ui.set_ready(false);
        ui.set_plan_editable(false);
        ui.set_has_task(true);
        if organizer_visible && !ui.get_log_expanded() {
            ui.set_panel(1);
        }
        ui.set_plan_filter(0);
        ui.set_progress(-1.0);
        ui.set_progress_note("".into());
        ui.set_plan_prev_enabled(false);
        ui.set_plan_next_enabled(false);
        let draft_matches = super::ui_state::organizer_plan_matches_draft(&self.state.borrow());
        ui.set_status(if !analysis {
            format!(
                "整理结束：已永久删除 {} 项（不可恢复）· 错误 {} 项；完整记录见「进度与日志」。",
                summary.deleted, summary.errors
            )
            .into()
        } else if draft_matches {
            "分析完成（只读）。请检查计划，然后确认执行整理。".into()
        } else {
            "分析完成（只读），但整理范围或规则已改变；须重新分析才能执行。".into()
        });
        // 新任务加载落地前清空上一任务的旧行：action id 是各任务库各自的 rowid，
        // 旧行在此窗口内仍可交互，会把勾选写进新任务库的同 id 动作。
        ui.set_plans(Rc::new(VecModel::from(Vec::<PlanRow>::new())).into());
        // 页面与就绪快照同一次开库取回：快照落地后按库真值点亮或禁用执行（C-11）。
        ui.load_plan(
            &self.out,
            &self.state.borrow().plan_load,
            path,
            if organizer_visible {
                ui.get_directory()
            } else {
                ui.get_organizer_directory_draft()
            }
            .to_string(),
            PlanQuery::page(0, 0, filter, false),
        );
        if self.close_after_if_idle(ui) {
            ui.quit();
        }
    }
}
