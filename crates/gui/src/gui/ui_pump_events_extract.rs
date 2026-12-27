//! 界面事件泵的解压任务事件：ExtractCount 清点门禁与文案（X-02）、ExtractDone 一段式收尾与失败列表刷新（X-06/U-10）（自 ui_pump_events.rs 拆分）。
use super::{extract_confirm_text, ui_pump::PumpView, PageKey, PathBuf, Summary, UiPump};
use jchtools_file_core::control::ArchiveCount;

impl UiPump {
    pub(super) fn handle_extract_count_progress(&self, ui: &impl PumpView, generation: u64, scanned: u64) {
        if ui.get_confirm_kind() == 1 && ui.get_active_page() == PageKey::Extract {
            let state = self.state.borrow();
            if generation == state.extract_generation && state.extract_count_cancel.is_some() {
                ui.set_confirm_text(extract_confirm_text(
                    &format!("正在清点压缩包… 已检查 {scanned} 个目录项"),
                    ui.get_directory().as_str(),
                ).into());
            }
        }
    }

    /// Event::ExtractCount 的处理：确认框仍开着（kind=1）且事件仍是当前代际才更新
    /// 文案；零发现不解除门禁，清点失败只留红条并关闭确认框（X-02）。
    pub(super) fn handle_extract_count(
        &self,
        ui: &impl PumpView,
        generation: u64,
        count: Result<ArchiveCount, String>,
    ) {
        let current = self.state.borrow().extract_generation;
        // 确认框仍开着（kind=1）且事件仍是当前代际才更新文案；用户已确认/返回、
        // 或已改目录重新发起清点时，过期事件整体丢弃，不打扰运行中状态（X-02）。
        if ui.get_confirm_kind() == 1 && ui.get_active_page() == PageKey::Extract && generation == current {
            self.state.borrow_mut().extract_count_cancel = None;
            match count {
                Ok(ArchiveCount {
                    archives,
                    git_directories,
                    quarantine_directories,
                    excluded_directories,
                    excluded_files,
                    link_entries,
                    protected_system_directories,
                    restricted_archives,
                    unreadable_archives,
                }) => {
                    let mut skipped = format!(
                        "清点范围外：Git 目录 {git_directories} 个、隔离目录 {quarantine_directories} 个、链接 {link_entries} 项、Windows 系统目录 {protected_system_directories} 个；用户排除：目录 {excluded_directories} 个、文件 {excluded_files} 个。\n未清点跳过的目录内部。"
                    );
                    if restricted_archives > 0 || unreadable_archives > 0 {
                        use std::fmt::Write as _;
                        let _ = write!(skipped, "\n整组含范围外分卷 {restricted_archives} 包、无法读取 {unreadable_archives} 包，原位保留。");
                    }
                    if let Some(notice) = super::ui_state::scope_notice(&self.state.borrow().config) {
                        skipped.push('\n');
                        skipped.push_str(&notice);
                    }
                    let text = if archives == 0 {
                        format!(
                            "按当前范围未发现可处理的压缩包，不启动空解压任务。\n{skipped}\n\n请选择「返回检查」，重新选择目录或调整规则。"
                        )
                    } else {
                        extract_confirm_text(
                            &format!("按当前范围清点到 {archives} 个压缩包。\n{skipped}"),
                            ui.get_directory().as_str(),
                        )
                    };
                    ui.set_confirm_text(text.into());
                    // 仅发现可处理的包时解除门禁；零发现只能返回检查。
                    ui.set_confirm_pending(archives == 0);
                }
                Err(error) => {
                    // 清点失败：关闭确认框只留红条——占位文案下继续允许确认
                    // 会让用户在数量未知的状态启动任务（X-02）。
                    ui.set_confirm_kind(0);
                    ui.set_confirm_pending(false);
                    ui.set_error_text(error.into());
                }
            }
        }
    }

    /// Event::ExtractDone 的处理：一段式收尾只清运行态并展示摘要，不改 ready/has_task
    /// （目录整理两段式专用）；如实报出删除与保留口径，并刷新失败列表当前页（U-10）。
    pub(super) fn finish_extract_task(&self, ui: &impl PumpView, path: PathBuf, summary: &Summary) {
        // X-02 一段式收尾：只清运行态与展示摘要；不改 ready/has_task（目录整理两段式专用）。
        {
            let mut s = self.state.borrow_mut();
            s.control = None;
            s.extracting = false;
            s.runtime = super::RuntimeMode::Organizer;
        }
        ui.set_busy(false);
        ui.set_paused(false);
        // 未完全解开的包不一定都成功移入「解压失败」（移动本身可能失败或未执行）：
        // 计数只报「未完全解开」，隔离数量另报，二者都不当成完成解压（X-06）。
        ui.set_quarantined_count(i32::try_from(summary.archives_quarantined).unwrap_or(i32::MAX));
        ui.set_progress(-1.0);
        ui.set_progress_note("".into());
        ui.set_metrics(summary.extract_description().into());
        // X-05/S-02：完整成功即永久删除原包及分卷，收尾必须如实报出删除与保留口径
        //（删除失败会让引擎中止整个任务走 Failed，因此这里不可能把失败报成成功）。
        ui.set_status(
            if summary.archives_failed == 0 {
                format!(
                    "解压结束：成功 {} 包 · 详情见「进度与日志」",
                    summary.archives_ok
                )
            } else {
                format!(
                    "解压结束：成功 {} 包 · 未完全解开 {} 包，已保留 · 请查看「失败列表」",
                    summary.archives_ok, summary.archives_failed
                )
            }
            .into(),
        );
        // U-10：任务结束后刷新失败列表当前页——收尾日志已全部落库，
        // 此刻取数才能看到完整的失败明细（任务结束后仍可查看）。
        self.refresh_finished_extract_list(ui, path);
        if self.close_after_if_idle(ui) {
            ui.quit();
        }
    }

    pub(super) fn finish_stopped_extract(
        &self, ui: &impl PumpView, path: Option<PathBuf>, summary: Option<&Summary>,
        reason: &str, cancelled: bool,
    ) {
        {
            let mut state = self.state.borrow_mut();
            state.control = None;
            state.extracting = false;
            state.runtime = super::RuntimeMode::Organizer;
        }
        ui.set_busy(false);
        ui.set_paused(false);
        ui.set_progress(-1.0);
        ui.set_progress_note("".into());
        if let Some(summary) = summary {
            ui.set_quarantined_count(i32::try_from(summary.archives_quarantined).unwrap_or(i32::MAX));
            ui.set_metrics(summary.extract_description().into());
        } else {
            ui.set_metrics("".into());
        }
        if cancelled {
            ui.set_status("已取消解压；已落盘结果和未清理源项保留".into());
        } else {
            ui.set_status("解压已停止；请查看原因与本次结果".into());
            ui.set_error_text(reason.into());
        }
        if let Some(path) = path {
            self.refresh_finished_extract_list(ui, path);
        }
        if self.close_after_if_idle(ui) {
            ui.quit();
        }
    }

    fn refresh_finished_extract_list(&self, ui: &impl PumpView, path: PathBuf) {
        if self.associate_extract_task(ui, path) {
            return;
        }
        if ui.get_active_page() == PageKey::Extract && ui.get_panel() == 2 {
            let page = self.state.borrow().fail_requested_page;
            ui.request_fail_page(&self.state, page);
        } else {
            self.state.borrow_mut().fail_gen += 1;
            ui.set_fail_page_label("进入失败列表后加载…".into());
        }
    }
}
