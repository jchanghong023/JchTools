//! 界面事件泵的 MD 与转 Markdown 事件：MdNeedsConfirm 冲突确认（M-07/M-11/U-09）、MdDone 终态与 CONVERTER_DONE/FAIL 子协议收尾（T-22/S1-03）（自 ui_pump_events.rs 拆分）。
use super::{log_panel_text, push_event_log, ui_pump::PumpView, PageKey, RuntimeMode, UiPump};

impl UiPump {
    /// 只接受尚未取消的 MD 操作的冲突通知，已停止或关窗不等候用户确认。
    pub(super) fn finish_md_confirm(&self, ui: &impl PumpView, text: String) {
        let (cancelled, closing) = {
            let state = self.state.borrow();
            let Some(control) = state.control.as_ref().filter(|_| state.runtime == RuntimeMode::Md) else {
                return;
            };
            (control.is_cancelled(), state.close_after || ui.stopping())
        };
        if cancelled || closing {
            if let Some(pending) = self.state.borrow().md_pending.as_ref() {
                let decision = if closing { "window_closing" } else { "cancelled_before_confirmation" };
                pending.log_decision(decision);
            }
            self.finish_md_task(ui, "MD 整理已取消；未写入输出".into());
            return;
        }

        self.refresh_runtime(ui);
        {
            let mut state = self.state.borrow_mut();
            state.control = None;
            push_event_log(&mut state.logs, format!("等待确认：{text}"));
            self.log_dirty.set(true);
        }
        ui.set_busy(false);
        ui.set_paused(false);
        ui.set_progress(-1.0);
        ui.set_progress_note("".into());
        ui.set_status("检测到同名输出；等待确认，尚未写入".into());
        ui.set_confirm_text(text.into());
        ui.set_acknowledge(false);
        ui.set_confirm_kind(4);
    }

    /// Event::MdDone 中 CONVERTER_DONE|（含统计收尾）与 CONVERTER_FAIL|（失败收尾）
    /// 两个子协议的解码与上屏；命中任一前缀返回 true（原臂以 continue 结束且不置
    /// terminal，不参与收尾日志上屏判定），否则返回 false 交回 MD 主分支收尾。
    pub(super) fn apply_converter_terminal(&self, ui: &impl PumpView, text: &str) -> bool {
        if let Some(rest) = text.strip_prefix("CONVERTER_DONE|") {
            let mut fields = rest.split('|');
            let success = fields.next().unwrap_or("0");
            let partial = fields.next().unwrap_or("0");
            let failed = fields.next().unwrap_or("0");
            let skipped_existing = fields.next().unwrap_or("0");
            let skipped_duplicate = fields.next().unwrap_or("0");
            let stopped = fields.next() == Some("1");
            let fast = fields.next().unwrap_or("0");
            let request_unconfirmed = fields.next() == Some("1");
            let not_started = fields.next().unwrap_or("0");
            let final_status = if request_unconfirmed {
                "请求结果未知，转换已中止"
            } else if stopped && failed != "0" {
                "已停止，转换失败"
            } else if stopped {
                "已停止"
            } else if partial != "0" || failed != "0" {
                "转换部分失败"
            } else if fast != "0" {
                "快速提取完成"
            } else {
                "转换完成"
            };
            let total_elapsed = {
                let mut s = self.state.borrow_mut();
                // T-22：收尾统计的总耗时从任务起算到本事件到达时刻。
                let elapsed = s.started.elapsed().as_secs_f64().max(0.001);
                s.convert_cancel = None;
                s.runtime = RuntimeMode::Organizer;
                s.convert_current.clear();
                if request_unconfirmed {
                    // 不沿用「安全停止后关窗」授权：代理尚未确认原请求是否结束。
                    s.close_after = false;
                }
                push_event_log(&mut s.convert_logs, format!(
                    "转 Markdown {final_status}：成功 {success}，部分提取 {partial}，快速提取 {fast}，失败 {failed}，已有结果跳过 {skipped_existing}，重复结果跳过 {skipped_duplicate}，未开始 {not_started}"
                ));
                self.log_dirty.set(true);
                elapsed
            };
            ui.set_busy(false);
            ui.set_paused(false);
            if stopped {
                ui.set_convert_progress(-1.0);
            } else if !request_unconfirmed {
                ui.set_convert_progress(1.0);
            }
            ui.set_convert_progress_note(final_status.into());
            ui.set_convert_metrics(format!("成功 {success} · 部分提取 {partial} · 快速提取 {fast} · 失败 {failed} · 已有结果跳过 {skipped_existing} · 重复结果跳过 {skipped_duplicate} · 未开始 {not_started} · 总耗时 {total_elapsed:.1}s").into());
            ui.set_convert_status(final_status.into());
            ui.set_convert_log_text(log_panel_text(&self.state.borrow().convert_logs).into());
            // 收尾日志直接上屏（S1-03 的例外路径），并清掉脏标记。
            self.convert_log_dirty.set(false);
            if ui.get_active_page() == PageKey::MarkdownConverter {
                ui.set_status(
                    if request_unconfirmed {
                        "转 Markdown 请求结果未知；后续文件未开始，详情见转换日志"
                    } else if stopped && failed != "0" {
                        "转 Markdown 已停止，但存在转换失败，详情见进度与日志"
                    } else if stopped {
                        "转 Markdown 已停止；已完成的输出保留"
                    } else if partial != "0" || failed != "0" {
                        "转 Markdown 部分失败，详情见进度与日志"
                    } else if fast != "0" {
                        "转 Markdown 快速提取完成，详情见转换日志"
                    } else {
                        "转 Markdown 已完成，详情见进度与日志"
                    }
                    .into(),
                );
            }
            if self.close_after_if_idle(ui) {
                ui.quit();
            }
            return true;
        }
        if let Some(error) = text.strip_prefix("CONVERTER_FAIL|") {
            let total_elapsed = {
                let mut s = self.state.borrow_mut();
                // T-22：失败收尾的总耗时同样从任务起算到本事件到达时刻
                //（与 DONE 分支同口径）。
                let elapsed = s.started.elapsed().as_secs_f64().max(0.001);
                s.convert_cancel = None;
                s.runtime = RuntimeMode::Organizer;
                s.convert_current.clear();
                push_event_log(&mut s.convert_logs, format!("转 Markdown 失败：{error}"));
                self.log_dirty.set(true);
                elapsed
            };
            ui.set_busy(false);
            ui.set_paused(false);
            ui.set_convert_progress(-1.0);
            ui.set_convert_progress_note("".into());
            // FAIL 代表真实错误；停止意图不是请求已确认取消的证据。
            // 正常取消已由 Summary.stopped 经 DONE 分类。
            ui.set_convert_metrics(format!("转换失败 · 总耗时 {total_elapsed:.1}s").into());
            ui.set_convert_status("转换失败，请查看日志".into());
            ui.set_error_text(error.into());
            if ui.get_active_page() == PageKey::MarkdownConverter {
                ui.set_status("转 Markdown 失败，详情见进度与日志".into());
            }
            ui.set_convert_log_text(log_panel_text(&self.state.borrow().convert_logs).into());
            // 收尾日志直接上屏（S1-03 的例外路径），并清掉脏标记。
            self.convert_log_dirty.set(false);
            if self.close_after_if_idle(ui) {
                ui.quit();
            }
            return true;
        }
        false
    }

    /// 合并/拆分结果以 worker 实际遇到的停止原因分类，不以稍后到达的取消点击推断。
    pub(super) fn fail_md_task(&self, ui: &impl PumpView, error: &str) {
        ui.set_error_text(error.into());
        self.finish_md_task(ui, format!("MD 整理失败：{error}"));
    }

    /// Event::MdDone 主分支的处理（非 CONVERTER 子协议）：MD 合并/拆分任务终态。
    pub(super) fn finish_md_task(&self, ui: &impl PumpView, text: String) {
        // U-03：短 MD 任务可能先于下一次轮询完成；释放 Control 前定格最终计数。
        self.refresh_runtime(ui);
        {
            let mut s = self.state.borrow_mut();
            s.control = None;
            s.md_pending = None;
            s.runtime = RuntimeMode::Organizer;
            push_event_log(&mut s.logs, text.clone());
            self.log_dirty.set(true);
        }
        ui.set_busy(false);
        ui.set_paused(false);
        ui.set_progress(-1.0);
        ui.set_progress_note("".into());
        ui.set_status(text.into());
        if self.close_after_if_idle(ui) {
            ui.quit();
        }
    }
}
