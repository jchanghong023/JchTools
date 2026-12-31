//! 一次只提交一个原包。传输已确认但尚未落盘时，下一轮只重试本地确认。

use super::{Cause, ClipboardFailure, Failure, Forwarding, Phase, Queue, Run, Stage, UploadFailure};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct BatchUpload {
    flight: Option<Flight>,
    retry: Option<Retry>,
}

struct Retry {
    failure: Failure,
    since: Option<Instant>,
    next: Instant,
    delay: Duration,
}

impl BatchUpload {
    pub(super) fn active(&self) -> bool {
        self.flight.is_some()
    }

    pub(super) fn failure(&self) -> Option<&Failure> {
        self.retry.as_ref().map(|retry| &retry.failure)
    }

    pub(super) fn recovering_since(&self) -> Option<Instant> {
        self.retry.as_ref().and_then(|retry| retry.since)
    }

    pub(super) fn start_if_due<F: Forwarding>(
        &mut self,
        run: &Run,
        io: &F,
        transfer: &F::Transmitter,
        pack: impl FnOnce() -> Result<Option<PathBuf>, Failure>,
    ) -> Result<(), (Stage, Failure)> {
        if self.active() || self.retry.as_ref().is_some_and(|retry| io.now() < retry.next) || run.stopping() {
            return Ok(());
        }
        let Some(zip) = pack().map_err(|error| (Stage::Pending, error))? else {
            return Ok(());
        };
        // 封包期间也可能收到停止请求，与停止标记在同一锁下决定是否启动。
        let mut state = run.lock();
        if state.stop.is_none() && !io.paused() {
            let transmitter = transfer.clone();
            let gate = Arc::clone(&run.state);
            self.flight = Some(Flight::start(zip, move |path| F::upload(transmitter, path, &gate))
                .map_err(|reason| (Stage::Local, Cause::Other.failure(reason)))?);
            state.status.phase = Phase::Uploading;
        }
        Ok(())
    }

    pub(super) fn settle(
        &mut self,
        queue: &mut Queue,
        run: &Run,
        wait: bool,
        now: impl FnOnce() -> Instant,
    ) -> Result<(), Failure> {
        let Some(active) = self.flight.as_mut() else { return Ok(()) };
        active.settle(wait);
        let Some(result) = active.result.take() else { return Ok(()) };
        let report = match result {
            Ok(()) => {
                if let Err(error) = queue.confirm(&active.zip) {
                    active.result = Some(Ok(()));
                    tracing::error!(event = "welink_batch_confirmation_failed", batch = ?active.zip.file_name(), stage = "persist_confirmation", transfer_confirmed = true, queue_confirmed = false, reason = %error, "传输已确认，但未能更新待发状态");
                    return Err(Failure::storage(error));
                }
                self.retry = None;
                "上传成功"
            }
            Err(UploadFailure(cause, outcome)) => {
                tracing::warn!(event = "welink_batch_not_confirmed", batch = ?active.zip.file_name(), stage = "transfer", queue_confirmed = false, decision = "preserve_queue", "未取得本批次传输确认，保留待发状态");
                let (report, reason) = match outcome {
                    ClipboardFailure::Deferred(reason) => ("等待发送", reason.into()),
                    ClipboardFailure::ClipboardBusy => ("未发出", "剪贴板正在被占用".into()),
                    ClipboardFailure::NotStarted(reason) => ("未发出", reason),
                    ClipboardFailure::Rejected(reason) => ("上传被拒绝", reason),
                    ClipboardFailure::Unconfirmed(reason) => ("上传未确认", reason),
                };
                if wait {
                    tracing::warn!(event = "welink_inflight_unconfirmed", error = %reason, "停止时上传未确认，保留原包");
                }
                let now = now();
                let delay = self.retry.as_ref().map_or(Duration::from_secs(5), |retry| {
                    (retry.delay * 2).min(Duration::from_secs(30))
                });
                self.retry = Some(Retry {
                    failure: cause.failure(reason),
                    since: cause.automatic().then(|| self.recovering_since().unwrap_or(now)),
                    next: now + delay,
                    delay,
                });
                report
            }
        };
        self.flight = None;
        run.record_upload(report, queue.count(), self.failure());
        Ok(())
    }
}

struct Flight {
    zip: PathBuf,
    worker: Option<JoinHandle<Result<(), UploadFailure>>>,
    result: Option<Result<(), UploadFailure>>,
}

impl Flight {
    fn start(
        zip: PathBuf,
        upload: impl FnOnce(&Path) -> Result<(), UploadFailure> + Send + 'static,
    ) -> Result<Self, String> {
        let target = zip.clone();
        let operation_id = jchtools_foundation::logging::new_operation_id();
        let span = tracing::info_span!("welink_batch_upload", %operation_id, batch = ?target.file_name());
        let _entered = span.clone().entered();
        tracing::info!(event = "welink_batch_upload_started", "开始上传本批次");
        let worker = thread::Builder::new()
            .name("welink-upload".into())
            .spawn(move || {
                let _span = span.enter();
                upload(&target)
            })
            .map_err(|error| {
                tracing::warn!(event = "welink_upload_spawn_failed", error_code = error.raw_os_error(), "无法启动 WeLink 上传工作");
                "无法启动 WeLink 上传工作，请稍后重试"
            })?;
        Ok(Self { zip, worker: Some(worker), result: None })
    }

    fn settle(&mut self, wait: bool) {
        if self.worker.as_ref().is_some_and(|worker| wait || worker.is_finished()) {
            if let Some(worker) = self.worker.take() {
                self.result = Some(worker.join().unwrap_or_else(|_| Err(UploadFailure(
                    Cause::Upload, ClipboardFailure::Unconfirmed("WeLink 上传工作异常结束".into()),
                ))));
            }
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.settle(true);
    }
}

#[cfg(test)]
#[test]
fn flight_settle_joins_worker_results() -> Result<(), String> {
    let mut failed = Flight::start(PathBuf::from("batch.zip"), |_| {
        Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed("boom".into())))
    })?;
    failed.settle(true);
    assert!(failed.worker.is_none());
    assert_eq!(failed.result, Some(Err(UploadFailure(
        Cause::Upload, ClipboardFailure::Unconfirmed("boom".into()),
    ))));

    let mut confirmed = Flight::start(PathBuf::from("batch.zip"), |_| Ok(()))?;
    confirmed.settle(false);
    confirmed.settle(true);
    assert_eq!(confirmed.result, Some(Ok(())));
    Ok(())
}

#[cfg(test)]
impl BatchUpload {
    #[allow(clippy::unwrap_used)]
    pub(super) fn uploading(
        zip: PathBuf,
        upload: impl FnOnce(&Path) -> Result<(), UploadFailure> + Send + 'static,
    ) -> Self {
        Self { flight: Some(Flight::start(zip, upload).unwrap()), retry: None }
    }
}
