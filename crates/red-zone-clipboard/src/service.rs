use std::{
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use chrono::Local;
use jchtools_foundation::{
    app_exit, app_paths,
    background_runtime::{publish, Status as BackgroundStatus},
    logging,
    tool_catalog::CapabilityKey,
};
use jchtools_welink_forwarding::greene_trans::{
    ClipboardFailure, ClipboardTransfer, CLIPBOARD_ZIP,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use crate::{
    packet::Packet,
    schedule::Schedule,
    source::{self, Read, Watch},
    Outcome, Phase, Record, Status,
};

const RECENT_LIMIT: usize = 10;
const STOP_LIMIT: Duration = Duration::from_secs(220);
const STOP_TIMEOUT: &str = "未能确认红区粘贴板停止，请稍后重试";

#[derive(Default)]
pub struct Controller {
    run: Arc<Run>,
}

impl Controller {
    /// 托盘后台只给本用户会话暴露启停和摘要，不经过管道传送剪贴板正文。
    pub fn command(&self, verb: &str) -> Result<String, String> {
        let request_id = logging::new_operation_id();
        let started = Instant::now();
        let _span =
            logging::operation_span_with_id("red_zone_clipboard", "control", &request_id).entered();
        tracing::debug!(
            event = "red_clipboard_background_requested",
            verb,
            "处理红区粘贴板请求"
        );
        let result = match verb {
            "start" => self.start(),
            "stop" => {
                self.run.stop();
                Ok(())
            }
            "status" => Ok(()),
            _ => Err("不支持此红区粘贴板请求".into()),
        };
        match result {
            Ok(()) => {
                let status = self.run.status();
                tracing::debug!(event = "red_clipboard_background_returned", phase = ?status.phase, elapsed_ms = logging::elapsed_ms(started), "已返回红区粘贴板状态");
                serde_json::to_string(&status).map_err(|_| "无法返回红区粘贴板状态".into())
            }
            Err(error) => {
                tracing::warn!(event = "red_clipboard_background_failed", %error, elapsed_ms = logging::elapsed_ms(started), "红区粘贴板请求失败");
                Err(error)
            }
        }
    }

    fn start(&self) -> Result<(), String> {
        self.start_with(
            |run| app_exit::listen_named_module("红区粘贴板", Run::exit_handler(run)),
            Run::forward,
        )
    }

    fn start_with<L: Send + 'static>(
        &self,
        register: impl FnOnce(&Arc<Run>) -> Result<L, String>,
        forward: impl FnOnce(&Arc<Run>) -> Result<End, String> + Send + 'static,
    ) -> Result<(), String> {
        let mut state = self.run.lock();
        if state.status.phase.active() {
            return Ok(());
        }
        let lifetime = register(&self.run)?;
        state.status.phase = Phase::Starting;
        state.failed = false;
        state.status.error = None;
        state.publish_status();
        state.stop_at = None;
        state.schedule = Schedule::default();
        let run = Arc::clone(&self.run);
        let span = tracing::Span::current();
        if let Err(error) = thread::Builder::new()
            .name("red-zone-clipboard".into())
            .spawn(move || {
                let _entered = span.enter();
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| forward(&run)))
                        .unwrap_or_else(|_| {
                            Err("红区粘贴板后台异常停止；无法确认的同名上传不会重发".into())
                        });
                let watch = run.lock().watch.take();
                drop(watch);
                drop(lifetime);
                run.finish(result);
            })
        {
            state.status.phase = Phase::Stopped;
            tracing::error!(
                event = "red_clipboard_worker_spawn_failed",
                code = error.raw_os_error(),
                "无法启动剪贴板后台线程"
            );
            return Err("无法启动红区粘贴板后台".into());
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    status: Status,
    schedule: Schedule,
    stop_at: Option<Instant>,
    watch: Option<Watch>,
    failed: bool,
}

impl State {
    fn background_status(&self) -> (BackgroundStatus, Option<&str>) {
        use BackgroundStatus as Status;
        match self.status.phase {
            Phase::Stopped if self.failed => (Status::Failed, Some("红区监听已异常停止")),
            Phase::Stopped => (Status::Pending, None),
            Phase::Starting => (Status::Starting, None),
            Phase::Listening | Phase::Waiting => (Status::Ready, self.status.error.as_deref()),
            Phase::Uploading => (Status::Working, None),
            Phase::Stopping => (Status::Stopping, None),
            Phase::Suspended => (
                Status::Failed,
                self.status.error.as_deref().or(Some("红区监听已暂停，请在专页查看原因")),
            ),
        }
    }

    fn publish_status(&self) {
        let (status, reason) = self.background_status();
        publish(CapabilityKey::RedZoneClipboard, status, reason);
    }

    fn reflect_pending(&mut self) {
        if self.stop_at.is_none() {
            self.status.phase = if self.schedule.next().is_some() {
                Phase::Waiting
            } else {
                Phase::Listening
            };
        }
        self.publish_status();
    }

    fn record_attempt(&mut self, packet: &Packet) {
        self.status.records.truncate(RECENT_LIMIT - 1);
        self.status.records.insert(
            0,
            Record {
                time: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                kind: packet.kind,
                bytes: packet.bytes,
                outcome: Outcome::Uploading,
                reason: None,
            },
        );
        self.status.phase = Phase::Uploading;
        self.status.error = None;
        self.publish_status();
    }
}

#[derive(Default)]
struct Run {
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Clone, Copy)]
enum End {
    Stopped,
    Suspended,
}

enum AfterUpload {
    Listen,
    Defer,
    Suspend,
}

type Launch<'a, Child> = dyn FnMut(&mut dyn FnMut() -> io::Result<Child>) -> io::Result<Child> + 'a;

impl Run {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn status(&self) -> Status {
        let state = self.lock();
        let mut status = state.status.clone();
        if state
            .stop_at
            .is_some_and(|stop| stop.elapsed() >= STOP_LIMIT)
            && status.phase == Phase::Stopping
        {
            status.error = Some(STOP_TIMEOUT.into());
        }
        status
    }

    fn stop(&self) {
        let watch = {
            let mut state = self.lock();
            if !state.status.phase.active() {
                if state.status.phase == Phase::Suspended {
                    state.status.phase = Phase::Stopped;
                    state.publish_status();
                }
                return;
            }
            if state.stop_at.is_none() {
                state.stop_at = Some(Instant::now());
                state.status.phase = Phase::Stopping;
                state.schedule = Schedule::default();
                state.publish_status();
                tracing::info!(
                    event = "red_clipboard_stop_requested",
                    "停止监听并等待已发起的上传"
                );
            }
            self.wake.notify_all();
            state.watch.take()
        };
        // 原生窗口可能正在调用 on_change；不能持锁等待它退出。
        drop(watch);
    }

    fn finish(&self, result: Result<End, String>) {
        let mut state = self.lock();
        state.schedule = Schedule::default();
        let result = if state.failed && result.is_ok() {
            Err("剪贴板监听意外退出，请重新启动监听".into())
        } else {
            result
        };
        state.status.phase = match result {
            Ok(End::Stopped) => Phase::Stopped,
            Ok(End::Suspended) if state.stop_at.is_some() => Phase::Stopped,
            Ok(End::Suspended) => Phase::Suspended,
            Err(error) => {
                tracing::warn!(event = "red_clipboard_stopped_with_error", %error, "红区粘贴板后台停止");
                state.failed = true;
                state.status.error = Some(error);
                Phase::Stopped
            }
        };
        state.publish_status();
        self.wake.notify_all();
    }

    fn exit_handler(
        run: &Arc<Self>,
    ) -> impl Fn(app_exit::Phase) -> Result<Vec<String>, String> + Send + Sync + 'static {
        let owner = Arc::downgrade(run);
        move |phase| {
            owner
                .upgrade()
                .map_or_else(|| Ok(Vec::new()), |run| run.exit(phase))
        }
    }

    fn exit(&self, phase: app_exit::Phase) -> Result<Vec<String>, String> {
        match phase {
            app_exit::Phase::Prepare => {
                let state = self.lock();
                if state.schedule.next().is_some()
                    || matches!(state.status.phase, Phase::Starting | Phase::Uploading | Phase::Stopping)
                {
                    return Ok(vec!["红区粘贴板".into()]);
                }
            }
            app_exit::Phase::Stop => {
                self.stop();
                let state = self.lock();
                let remaining = state
                    .stop_at
                    .map_or(STOP_LIMIT, |stop| STOP_LIMIT.saturating_sub(stop.elapsed()));
                let (state, _) = self
                    .wake
                    .wait_timeout_while(state, remaining, |state| state.status.phase.active())
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.status.phase.active() {
                    return Err(STOP_TIMEOUT.into());
                }
            }
            app_exit::Phase::Cancel => self.wake.notify_all(),
        }
        Ok(Vec::new())
    }

    fn on_change(&self, sequence: u32) {
        let mut state = self.lock();
        if state.stop_at.is_none() && state.schedule.observe(sequence, Instant::now()) {
            if state.status.phase == Phase::Listening {
                state.status.phase = Phase::Waiting;
            }
            self.wake.notify_all();
        }
    }

    fn next_due(&self) -> Option<u32> {
        let mut state = self.lock();
        loop {
            if state.stop_at.is_some() {
                return None;
            }
            if app_exit::paused() {
                state = self.wait(state, Duration::from_millis(100));
                continue;
            }
            if let Some((sequence, due)) = state.schedule.next() {
                let delay = due.saturating_duration_since(Instant::now());
                if delay.is_zero() {
                    return Some(sequence);
                }
                state = self.wait(state, delay);
            } else {
                state = self
                    .wake
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>, delay: Duration) -> MutexGuard<'a, State> {
        self.wake
            .wait_timeout(state, delay)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }

    fn forward(self: &Arc<Self>) -> Result<End, String> {
        let root = app_paths::state_dir()?.join("red-zone-clipboard");
        self.forward_with(
            &root,
            ClipboardTransfer::configured,
            |run| Watch::start(Self::change_handler(run)),
            |run, staging, transfer| {
                run.drive(staging, source::read_at, source::sequence, |zip, launch| {
                    transfer.upload(zip, |command| {
                        source::hold_for_submission(|| launch(&mut || command.spawn()))
                    })
                })
            },
        )
    }

    fn change_handler(run: &Arc<Self>) -> impl Fn(source::Event) + Send + 'static {
        let owner = Arc::downgrade(run);
        move |event| {
            let Some(run) = owner.upgrade() else {
                return;
            };
            match event {
                source::Event::Changed(sequence) => run.on_change(sequence),
                source::Event::Failed => {
                    // 监听线程不能调用 stop 等待自身，交给被唤醒的工作线程回收。
                    let mut state = run.lock();
                    if state.stop_at.is_none() {
                        tracing::error!(
                            event = "red_clipboard_listener_failed",
                            "剪贴板监听异常退出，停止接收并等待已发起的上传"
                        );
                        state.failed = true;
                        state.stop_at = Some(Instant::now());
                        state.status.phase = Phase::Stopping;
                        state.schedule = Schedule::default();
                        state.publish_status();
                        run.wake.notify_all();
                    }
                }
            }
        }
    }

    fn forward_with<T>(
        self: &Arc<Self>,
        root: &Path,
        configure: impl FnOnce(&Path) -> Result<T, String>,
        watch: impl FnOnce(&Arc<Self>) -> Result<Watch, String>,
        drive: impl FnOnce(&Self, &Path, T) -> End,
    ) -> Result<End, String> {
        let transfer = configure(root)?;
        if self.lock().stop_at.is_some() {
            return Ok(End::Stopped);
        }
        let staging = staging_directory(root)?;
        let watch = watch(self)?;
        {
            let mut state = self.lock();
            if state.stop_at.is_some() {
                return Ok(End::Stopped);
            }
            state.watch = Some(watch);
            state.reflect_pending();
        }
        tracing::info!(
            event = "red_clipboard_listening",
            "开始监听当前会话剪贴板变化"
        );
        Ok(drive(self, &staging, transfer))
    }

    fn drive<Child>(
        &self,
        staging: &Path,
        mut read: impl FnMut(u32) -> Read,
        mut current: impl FnMut() -> u32,
        mut upload: impl FnMut(&Path, &mut Launch<'_, Child>) -> Result<(), ClipboardFailure>,
    ) -> End {
        while let Some(sequence) = self.next_due() {
            match read(sequence) {
                Read::Busy => {
                    let mut state = self.lock();
                    if state.schedule.is_current(sequence)
                        && !state.schedule.retry_busy(sequence, Instant::now())
                    {
                        tracing::error!(
                            event = "red_clipboard_read_exhausted",
                            clipboard_sequence = sequence,
                            stage = "read_clipboard",
                            error_type = "clipboard_occupied",
                            upload_started = false,
                            "剪贴板读取重试耗尽，未上传本次内容"
                        );
                        state.status.error = Some("剪贴板正在被占用，未上传本次内容".into());
                        state.reflect_pending();
                    }
                }
                Read::Stale => {
                    let observed = current();
                    let mut state = self.lock();
                    if state.schedule.is_current(sequence) {
                        if observed == sequence {
                            state.schedule.consume(sequence);
                        } else {
                            state.schedule.observe(observed, Instant::now());
                        }
                    }
                    state.reflect_pending();
                    tracing::debug!(
                        event = "red_clipboard_sequence_superseded",
                        clipboard_sequence = sequence,
                        observed_sequence = observed,
                        stage = "read_clipboard",
                        upload_started = false,
                        "本次读取对象已失效，未开始上传"
                    );
                }
                Read::Skipped(reason) => self.discard(sequence, reason),
                Read::Payload(payload) => {
                    if !self.lock().schedule.is_current(sequence) {
                        continue;
                    }
                    match Packet::pack(payload, staging) {
                        Ok(packet) => loop {
                            match self.send(sequence, &packet, &mut current, &mut upload) {
                                AfterUpload::Listen => break,
                                AfterUpload::Suspend => return End::Suspended,
                                AfterUpload::Defer => {
                                    let state = self.lock();
                                    if !state.schedule.is_current(sequence) {
                                        break;
                                    }
                                    drop(self.wait(state, Duration::from_millis(250)));
                                    if app_exit::paused() {
                                        break;
                                    }
                                }
                            }
                        },
                        Err(reason) => self.discard(sequence, &reason),
                    }
                }
            }
        }
        End::Stopped
    }

    fn discard(&self, sequence: u32, reason: &str) {
        let mut state = self.lock();
        if state.schedule.consume(sequence) {
            tracing::info!(
                event = "red_clipboard_copy_skipped",
                reason,
                "未上传本次剪贴板内容"
            );
            state.status.error = Some(reason.into());
            state.reflect_pending();
        }
    }

    fn send<Child>(
        &self,
        sequence: u32,
        packet: &Packet,
        current: &mut impl FnMut() -> u32,
        upload: &mut impl FnMut(&Path, &mut Launch<'_, Child>) -> Result<(), ClipboardFailure>,
    ) -> AfterUpload {
        // 上传模块在进程创建前还会重读受管授权；先丢弃已被取消或替换的临时包。
        if !self.lock().schedule.is_current(sequence) {
            return AfterUpload::Listen;
        }
        let mut attempted = false;
        let mut superseded = false;
        let result = upload(packet.path(), &mut |spawn| {
            let mut state = self.lock();
            if state.stop_at.is_some() || app_exit::paused() {
                superseded = true;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let now = Instant::now();
            let observed = current();
            if observed != sequence {
                if state.schedule.is_current(sequence) {
                    state.schedule.observe(observed, now);
                }
                superseded = true;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            if !state.schedule.begin_attempt(sequence, now) {
                superseded = true;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            // 与停止请求同锁；一旦接受停止，就不会再创建上传进程。
            attempted = true;
            state.record_attempt(packet);
            tracing::info!(event = "red_clipboard_upload_started", kind = ?packet.kind, bytes = packet.bytes, "提交固定名剪贴板包");
            spawn()
        });
        let mut state = self.lock();
        if superseded && matches!(result, Err(ClipboardFailure::NotStarted(_))) {
            state.reflect_pending();
            return AfterUpload::Listen;
        }
        let (outcome, reason, pause) = match result {
            Ok(()) => (Outcome::Success, None, false),
            Err(ClipboardFailure::Deferred(reason)) => {
                state.status.error = Some(reason.into());
                state.reflect_pending();
                return AfterUpload::Defer;
            }
            Err(ClipboardFailure::ClipboardBusy) => {
                if state.schedule.is_current(sequence)
                    && !state.schedule.retry_busy(sequence, Instant::now())
                {
                    state.status.error = Some("剪贴板正在被占用，未上传本次内容".into());
                }
                state.reflect_pending();
                return AfterUpload::Listen;
            }
            Err(ClipboardFailure::Rejected(error)) => (Outcome::Failed, Some(error), false),
            Err(ClipboardFailure::NotStarted(error)) => {
                state.schedule.consume(sequence);
                (Outcome::Failed, Some(error), false)
            }
            Err(ClipboardFailure::Unconfirmed(error)) => (Outcome::Unconfirmed, Some(error), true),
        };
        tracing::info!(event = "red_clipboard_upload_finished", kind = ?packet.kind, bytes = packet.bytes, ?outcome, reason = reason.as_deref(), "本地剪贴板上传结果");
        state.status.error.clone_from(&reason);
        if attempted {
            if let Some(record) = state.status.records.first_mut() {
                record.outcome = outcome;
                record.reason = reason;
            }
        }
        if pause {
            AfterUpload::Suspend
        } else {
            state.reflect_pending();
            AfterUpload::Listen
        }
    }
}

fn staging_directory(root: &Path) -> Result<PathBuf, String> {
    let staging = root.join("staging");
    let result = (|| {
        match fs::create_dir(&staging) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(&staging)?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        // 在独占发送者租约内清理本工具未正常退出时留下的临时包。
        for entry in fs::read_dir(&staging)? {
            let entry = entry?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with("clipboard-")
            {
                continue;
            }
            let info = fs::symlink_metadata(entry.path())?;
            if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                continue;
            }
            let packet = entry.path().join(CLIPBOARD_ZIP);
            match fs::symlink_metadata(&packet) {
                Ok(info)
                    if info.is_file()
                        && info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 =>
                {
                    fs::remove_file(packet)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
                Ok(_) => continue,
            }
            // 只删除空目录，不扫描或删除不属于固定包的文件。
            if let Err(error) = fs::remove_dir(entry.path()) {
                if error.kind() != io::ErrorKind::DirectoryNotEmpty {
                    return Err(error);
                }
            }
        }
        Ok(staging)
    })();
    result.map_err(|error| {
        tracing::warn!(
            event = "red_clipboard_staging_failed",
            code = error.raw_os_error(),
            "剪贴板临时包目录不可用"
        );
        "剪贴板临时包目录不可用，请检查应用数据权限".into()
    })
}

#[cfg(test)]
mod tests;
