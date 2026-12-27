use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate, TimeDelta, TimeZone, Utc};
use jchtools_foundation::{background_runtime::{publish, Status}, tool_catalog::CapabilityKey};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};

const CATCH_UP: Duration = Duration::from_mins(5);
/// 时钟回拨或异常远期记录时避免单次等待溢出 Instant；到期后重新按当前时间判定。
const MAX_WAIT: Duration = Duration::from_hours(24);
const SCHEDULE_CORRUPT: &str = "更新调度状态损坏";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClockEvent {
    Suspended,
    Resumed(Instant),
    Changed(Instant),
    IntakeResumed,
    Stop,
}

#[derive(Default)]
pub(super) struct Check {
    cancel: AtomicBool,
    state: Mutex<CheckState>,
}

#[derive(Default)]
struct CheckState {
    accepting: bool,
    active: bool,
    operation_id: String,
    remind: bool,
    installing: bool,
}

pub(super) struct InstallPermit(Arc<Check>);

impl Drop for InstallPermit {
    fn drop(&mut self) {
        self.0.state().installing = false;
    }
}

impl Check {
    fn state(&self) -> std::sync::MutexGuard<'_, CheckState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn begin_install(self: &Arc<Self>) -> Result<InstallPermit, String> {
        let mut state = self.state();
        if !state.accepting || state.installing {
            return Err("后台暂停接单或已有安装正在启动".into());
        }
        state.installing = true;
        Ok(InstallPermit(Arc::clone(self)))
    }

    fn begin(self: &Arc<Self>, automatic: bool) -> Result<Option<String>, String> {
        let accepted = self.submit(automatic, |check, id| {
            let _scope = jchtools_foundation::logging::operation_span_with_id("app_update", "check_updates", id).entered();
            let prepared = jchtools_assets::app_update::prepare_check()?;
            let span = tracing::Span::current();
            let check = Arc::clone(check);
            std::thread::Builder::new().name("jchtools-update-check".into()).spawn(move || {
                let _entered = span.enter();
                let version = prepared.complete(&check.cancel);
                check.finish(version, |version| super::update_prompt::show(&check, version));
            }).map_err(|error| format!("无法启动后台更新检查：{error}"))?;
            Ok(())
        })?;
        if let Some(check_id) = &accepted {
            tracing::info!(event = "update_check_admitted", check_id = check_id.as_str(),
                trigger = if automatic { "scheduled" } else { "manual" });
        }
        Ok(accepted)
    }

    fn finish(&self, version: Option<String>, show: impl FnOnce(String)) {
        let remind = {
            let mut state = self.state();
            state.active = false;
            state.remind && !self.cancel.load(Ordering::Acquire)
        };
        if let Some(version) = version.filter(|_| remind) {
            tracing::info!(event = "update_auto_ready", version = %version, "自动更新已就绪，交由后台提醒");
            show(version);
        }
    }

    #[cfg(test)]
    fn launch(
        self: &Arc<Self>,
        work: impl FnOnce(&AtomicBool) + Send + 'static,
    ) -> Result<bool, String> {
        self.launch_with(|check| {
            std::thread::Builder::new()
                .name("jchtools-update-check".into())
                .spawn(move || check.run(work))
                .map(|_| ())
        })
    }

    #[cfg(test)]
    fn run(&self, check: impl FnOnce(&AtomicBool)) {
        check(&self.cancel);
        self.finish(None, |_| unreachable!());
    }

    #[cfg(test)]
    fn launch_with(
        self: &Arc<Self>,
        launch: impl FnOnce(Arc<Self>) -> io::Result<()>,
    ) -> Result<bool, String> {
        self.submit(false, |this, _| {
            launch(Arc::clone(this)).map_err(|error| format!("无法启动后台更新检查：{error}"))
        }).map(|id| id.is_some())
    }

    fn submit(
        self: &Arc<Self>,
        automatic: bool,
        launch: impl FnOnce(&Arc<Self>, &str) -> Result<(), String>,
    ) -> Result<Option<String>, String> {
        let mut state = self.state();
        if !state.accepting {
            return Ok(None);
        }
        if state.active {
            state.remind |= automatic;
            return Ok(Some(state.operation_id.clone()));
        }
        let operation_id = jchtools_foundation::logging::new_operation_id();
        self.cancel.store(false, Ordering::Release);
        launch(self, &operation_id)?;
        state.active = true;
        state.remind = automatic;
        state.operation_id.clone_from(&operation_id);
        Ok(Some(operation_id))
    }
}

pub(super) struct Updates {
    check: Arc<Check>,
    clock: mpsc::Sender<ClockEvent>,
}

impl Updates {
    pub(super) fn new() -> Option<(Self, mpsc::Receiver<ClockEvent>)> {
        Some(Self::accepting())
    }

    fn accepting() -> (Self, mpsc::Receiver<ClockEvent>) {
        let (clock, events) = mpsc::channel();
        let check = Arc::new(Check::default());
        check.state().accepting = true;
        (Self { check, clock }, events)
    }

    pub(super) fn clock(&self) -> mpsc::Sender<ClockEvent> {
        self.clock.clone()
    }

    pub(super) fn start(&self, events: mpsc::Receiver<ClockEvent>) {
        self.start_schedule(
            events,
            std::env::current_exe,
            jchtools_assets::app_update::directory,
            || (Local::now(), Instant::now()),
            |check| check.begin(true).map(|id| id.is_some()),
            jchtools_codeagent::sharing::report_software_usage,
        );
    }

    fn start_schedule<Z: TimeZone>(
        &self,
        events: mpsc::Receiver<ClockEvent>,
        executable: impl FnOnce() -> io::Result<std::path::PathBuf> + Send + 'static,
        directory: impl FnOnce() -> Result<std::path::PathBuf, String> + Send + 'static,
        clock: impl FnMut() -> (DateTime<Z>, Instant) + Send + 'static,
        mut launch: impl FnMut(&Arc<Check>) -> Result<bool, String> + Send + 'static,
        mut report_usage: impl FnMut() + Send + 'static,
    ) {
        self.start_with(events, Instant::now(), |events, check, started| {
            std::thread::Builder::new()
                .name("jchtools-update-schedule".into())
                .spawn(move || {
                    run_schedule(events, started, executable(), directory, clock, || {
                        // 仅在常驻周期到期后借用调度线程，更新已独立派发，不等待下载或上报。
                        let dispatched = launch(&check);
                        if !matches!(dispatched, Ok(false)) {
                            report_usage();
                        }
                        dispatched
                    });
                })
                .map(|_| ())
        });
    }

    fn start_with(
        &self,
        events: mpsc::Receiver<ClockEvent>,
        started: Instant,
        launch_scheduler: impl FnOnce(mpsc::Receiver<ClockEvent>, Arc<Check>, Instant) -> io::Result<()>,
    ) {
        if let Err(error) = launch_scheduler(events, Arc::clone(&self.check), started) {
            publish(CapabilityKey::Updates, Status::Failed, Some("无法启动自动更新调度"));
            tracing::warn!(event = "update_schedule_spawn_failed", %error, "无法启动自动更新调度");
        }
    }

    pub(super) fn check_now(&self) -> Result<String, String> {
        self.check.begin(false)?.ok_or_else(|| "后台正在退出，未开始检查更新".into())
    }

    #[cfg(test)]
    fn check_now_with(
        &self,
        launch: impl FnOnce(&Arc<Check>) -> Result<bool, String>,
    ) -> Result<(), String> {
        if launch(&self.check)? {
            Ok(())
        } else {
            Err("后台正在退出，未开始检查更新".into())
        }
    }

    pub(super) fn pause(&self) -> bool {
        let mut state = self.check.state();
        state.accepting = false;
        state.active || state.installing
    }

    pub(super) fn resume(&self) {
        self.check.state().accepting = true;
        let _ = self.clock.send(ClockEvent::IntakeResumed);
    }

    pub(super) fn cancel_active(&self) {
        self.check.cancel.store(true, Ordering::Release);
    }

    pub(super) fn active(&self) -> bool {
        let state = self.check.state();
        state.active || state.installing
    }

    pub(super) fn stop(&self) {
        let _ = self.pause();
        self.cancel_active();
        publish(CapabilityKey::Updates, Status::Stopping, None);
        let _ = self.clock.send(ClockEvent::Stop);
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_schedule<Z: TimeZone>(
    events: mpsc::Receiver<ClockEvent>,
    started: Instant,
    executable: io::Result<std::path::PathBuf>,
    directory: impl FnOnce() -> Result<std::path::PathBuf, String>,
    clock: impl FnMut() -> (DateTime<Z>, Instant),
    launch: impl FnMut() -> Result<bool, String>,
) {
    if let Err(error) =
        schedule_installation(executable, directory, &events, started, clock, launch)
    {
        publish(CapabilityKey::Updates, Status::Failed, Some("自动更新调度已停止"));
        tracing::warn!(event = "update_schedule_stopped", %error, "自动更新调度已停止");
    }
}

fn schedule_installation<Z: TimeZone>(
    executable: io::Result<std::path::PathBuf>,
    directory: impl FnOnce() -> Result<std::path::PathBuf, String>,
    events: &mpsc::Receiver<ClockEvent>,
    started: Instant,
    mut clock: impl FnMut() -> (DateTime<Z>, Instant),
    launch: impl FnMut() -> Result<bool, String>,
) -> Result<(), String> {
    let exe = executable.map_err(|error| error.to_string())?;
    if installed_at(&exe.with_file_name("update-installed"))?.is_none() {
        publish(CapabilityKey::Updates, Status::Disabled, Some("当前运行目录不属于正式安装"));
        tracing::info!(event = "update_schedule_disabled", reason = "not_installed", "自动更新调度未启用");
        return Ok(());
    }
    let dir = directory()?;
    publish(CapabilityKey::Updates, Status::Ready, None);
    tracing::info!(event = "update_schedule_started", "自动更新调度已启动");
    dispatch_schedule(
        events,
        started,
        |wake| claim(&dir, wake, || clock()).map_err(|error| error.to_string()),
        launch,
    )
}

fn installed_at(path: &Path) -> Result<Option<DateTime<Utc>>, String> {
    let marker = match fs::symlink_metadata(path) {
        Ok(marker)
            if marker.is_file() && marker.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 =>
        {
            marker
        }
        Ok(_) => return Err("安装时间标记无效".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    marker
        .modified()
        .map(|time| Some(DateTime::<Utc>::from(time)))
        .map_err(|error| error.to_string())
}

fn dispatch_schedule(
    events: &mpsc::Receiver<ClockEvent>,
    started: Instant,
    mut claim: impl FnMut(&mut Wake) -> Result<Plan, String>,
    mut launch: impl FnMut() -> Result<bool, String>,
) -> Result<(), String> {
    let mut wake = Wake {
        refresh: Some(started),
        ..Wake::default()
    };
    let mut deferred = false;
    loop {
        while let Ok(event) = events.try_recv() {
            wake.handle(event);
        }
        if wake.stopped {
            return Ok(());
        }
        if wake.suspended {
            let Ok(event) = events.recv() else {
                return Ok(());
            };
            wake.handle(event);
            continue;
        }
        let plan = if deferred {
            Plan::Check
        } else {
            match claim(&mut wake) {
                Ok(plan) => plan,
                Err(error) if error == SCHEDULE_CORRUPT => return Err(error),
                Err(error) => {
                    tracing::warn!(event = "update_schedule_claim_failed", %error,
                        retry_ms = 60_000, "自动更新调度状态暂时不可用，稍后重试");
                    match wait_schedule_retry(events, Duration::from_secs(60)) {
                        RetryWait::Event(event) => { wake.handle(event); continue; }
                        RetryWait::Timeout => continue,
                        RetryWait::Closed => return Ok(()),
                    }
                }
            }
        };
        match plan {
            Plan::Check => match launch() {
                Ok(true) => deferred = false,
                Ok(false) => {
                    deferred = true;
                    tracing::debug!(event = "update_check_deferred", "自动更新检查因退出或暂停暂缓");
                    let Ok(event) = events.recv() else {
                        return Ok(());
                    };
                    wake.handle(event);
                }
                Err(error) => {
                    deferred = false;
                    publish(CapabilityKey::Updates, Status::Failed, Some("无法派发自动更新检查"));
                    tracing::warn!(event = "update_check_spawn_failed", %error, "无法派发自动更新检查");
                }
            },
            Plan::Wait(delay) => match events.recv_timeout(delay) {
                Ok(event) => wake.handle(event),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RetryWait {
    Event(ClockEvent),
    Timeout,
    Closed,
}

fn wait_schedule_retry(events: &mpsc::Receiver<ClockEvent>, retry: Duration) -> RetryWait {
    match events.recv_timeout(retry) {
        Ok(event) => RetryWait::Event(event),
        Err(mpsc::RecvTimeoutError::Timeout) => RetryWait::Timeout,
        Err(mpsc::RecvTimeoutError::Disconnected) => RetryWait::Closed,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Wait(Duration),
    Check,
}

#[derive(Default)]
struct Wake {
    pending: Option<Instant>,
    refresh: Option<Instant>,
    suspended: bool,
    stopped: bool,
}

impl Wake {
    fn handle(&mut self, event: ClockEvent) {
        match event {
            ClockEvent::Suspended => self.suspended = true,
            ClockEvent::Resumed(at) => {
                self.suspended = false;
                // 若补查截止发生在休眠期间，恢复后重新给足补查时间。
                self.pending = self.pending.filter(|deadline| *deadline > at);
                self.refresh = Some(at);
            }
            ClockEvent::Changed(at) => {
                self.refresh.get_or_insert(at);
            }
            ClockEvent::IntakeResumed => {}
            ClockEvent::Stop => self.stopped = true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Schedule {
    /// 最近一次实际发起自动检查的时间；缺失表示首次启动或旧记录只有日期。
    #[serde(default)]
    last: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Current(Schedule),
    Legacy((NaiveDate, Option<NaiveDate>)),
}

impl Schedule {
    fn plan(&mut self, wake: &mut Wake, now: DateTime<Utc>, monotonic: Instant) -> Plan {
        let refresh = wake.refresh.take();
        let due = self.last.map(|last| last + TimeDelta::minutes(10));
        if let Some(due) = due.filter(|due| now < *due) {
            // 未到期沿用剩余间隔；回拨后的等待同样受 due 约束，不立即补查。
            wake.pending = None;
            return Plan::Wait(
                (due - now)
                    .to_std()
                    .unwrap_or_default()
                    .min(MAX_WAIT),
            );
        }
        let deadline = match wake.pending {
            Some(pending) => Some(pending),
            None => refresh.map(|at| at + CATCH_UP),
        };
        if let Some(deadline) = deadline.filter(|deadline| *deadline > monotonic) {
            wake.pending = Some(deadline);
            return Plan::Wait(deadline.duration_since(monotonic));
        }
        wake.pending = None;
        Plan::Check
    }
}

fn safe_file(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    let file = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("更新调度文件不是普通文件"));
    }
    Ok(file)
}

fn load(path: &Path) -> io::Result<Schedule> {
    match safe_file(OpenOptions::new().read(true), path) {
        Ok(file) => {
            let stored: Stored = serde_json::from_reader(file)
                .map_err(|_| io::Error::new(ErrorKind::InvalidData, SCHEDULE_CORRUPT))?;
            Ok(match stored {
                Stored::Current(schedule) => schedule,
                // 旧记录只有日期，保留原文件不改写；首次按无精确发起时间处理。
                Stored::Legacy((handled, attempted)) => {
                    tracing::info!(event = "update_schedule_legacy", %handled, ?attempted,
                        "旧检查记录没有准确时刻，按首次启动延迟检查");
                    Schedule::default()
                }
            })
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Schedule::default()),
        Err(error) => Err(error),
    }
}

fn save(path: &Path, schedule: &Schedule) -> io::Result<()> {
    let staging = path.with_extension("new");
    match fs::remove_file(&staging) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)?;
    file.write_all(&serde_json::to_vec(schedule)?)?;
    file.sync_all()?;
    drop(file);
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let source = wide(&staging);
    let target = wide(path);
    // SAFETY: 两个缓冲区均为仍存活的 NUL 结尾绝对路径；调度锁覆盖替换全过程。
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn claim<Z: TimeZone>(
    dir: &Path,
    wake: &mut Wake,
    clock: impl FnOnce() -> (DateTime<Z>, Instant),
) -> io::Result<Plan> {
    let lock = safe_file(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
        &dir.join("schedule.lock"),
    )?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let path = dir.join("schedule");
    let mut schedule = load(&path)?;
    // 读取与实际领取之间的时钟、日期和状态均在同一把跨进程锁下判定。
    let (now, monotonic) = clock();
    let now = now.with_timezone(&Utc);
    if let Some(last) = schedule.last.filter(|last| now < *last) {
        tracing::warn!(event = "update_schedule_clock_rollback", last = %last, now = %now, "检测到时钟回拨，等待满一个间隔");
    }
    let plan = schedule.plan(wake, now, monotonic);
    match plan {
        Plan::Check => {
            // 先持久化再派发：失败、退出或崩溃都计入本周期。
            schedule.last = Some(now);
            save(&path, &schedule)?;
            tracing::info!(event = "update_schedule_check_claimed", at = %now, "已领取自动更新检查");
        }
        Plan::Wait(delay) => {
            tracing::debug!(event = "update_schedule_wait", wait_ms = delay.as_millis() as u64, at = %now, "等待下一次自动更新检查");
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{service_fixture, Command, ModelState, Work};
    use chrono::FixedOffset;

    #[test]
    fn declining_tray_exit_keeps_updates_running_until_confirmed_exit_cancels_them() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        service.model = ModelState::Ready;
        let (updates, clock) = Updates::new().unwrap();
        let mut pending = None;
        assert!(updates
            .check
            .launch_with(|check| {
                pending = Some(check);
                Ok(())
            })
            .unwrap());
        let check = pending.unwrap();
        assert!(updates.pause(), "退出预检发现仍有在途更新");
        service.updates = Some(updates);
        service.exit_preparing = true;
        service.handle(Command::ExitCoordinated(Ok(None)));
        assert!(service.exit_pending.is_none());
        assert!(!service.intake_paused());
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(matches!(clock.try_recv(), Ok(ClockEvent::IntakeResumed)));
        assert!(
            !check.cancel.load(Ordering::Acquire),
            "拒绝退出必须保留在途更新"
        );

        assert!(service.updates.as_ref().unwrap().pause());
        service.exit_preparing = true;
        let (ready, acknowledged) = mpsc::sync_channel(1);
        service.handle(Command::ExitWaiting(ready, false));
        acknowledged.try_recv().unwrap();
        check.run(|cancel| {
            assert!(
                cancel.load(Ordering::Acquire),
                "确认退出后的收尾必须向正在进行的更新发出取消请求"
            );
        });
        assert!(service.exit_pending.is_some());
        assert!(service.intake_paused());
        assert!(matches!(clock.try_recv(), Err(mpsc::TryRecvError::Empty)));
        Ok(())
    }

    fn time(day: u32, hour: u32, minute: u32) -> io::Result<DateTime<Utc>> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, minute, 0)
            .single()
            .ok_or_else(|| io::Error::other("无效测试时间"))
    }

    fn no_new_check(check: &Arc<Check>) -> Result<bool, String> {
        check.launch_with(|_| panic!("不能启动新的更新检查"))
    }

    #[test]
    fn first_start_waits_five_minutes_before_first_check() -> io::Result<()> {
        let now = time(22, 10, 0)?;
        let start = Instant::now();
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        let mut schedule = Schedule::default();
        assert_eq!(schedule.plan(&mut wake, now, start), Plan::Wait(CATCH_UP));
        assert_eq!(
            schedule.plan(&mut wake, now, start + CATCH_UP - Duration::from_millis(1)),
            Plan::Wait(Duration::from_millis(1))
        );
        assert_eq!(
            schedule.plan(&mut wake, now, start + CATCH_UP),
            Plan::Check
        );
        Ok(())
    }

    #[test]
    fn transient_schedule_error_waits_instead_of_stopping_scheduler() -> io::Result<()> {
        let (send, receive) = mpsc::channel();
        let started = Instant::now();
        dispatch_schedule(
            &receive,
            started,
            |_| {
                let wake = send.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(20));
                    let _ = wake.send(ClockEvent::Stop);
                });
                Err("schedule lock busy".into())
            },
            || panic!("瞬态状态错误后不能立即开始检查"),
        ).map_err(io::Error::other)?;
        Ok(())
    }

    #[test]
    fn schedule_retry_wait_distinguishes_timeout_event_and_close() {
        let (send, receive) = mpsc::channel();
        assert_eq!(wait_schedule_retry(&receive, Duration::from_millis(1)), RetryWait::Timeout);
        send.send(ClockEvent::IntakeResumed).unwrap();
        assert_eq!(wait_schedule_retry(&receive, Duration::from_secs(1)), RetryWait::Event(ClockEvent::IntakeResumed));
        drop(send);
        assert_eq!(wait_schedule_retry(&receive, Duration::from_secs(1)), RetryWait::Closed);
    }

    #[test]
    fn ten_minute_boundary_allows_check_only_when_full_interval_elapsed() -> io::Result<()> {
        let last = time(22, 10, 0)?;
        let due = last + TimeDelta::minutes(10);
        let mut schedule = Schedule { last: Some(last) };
        let mut wake = Wake::default();
        let start = Instant::now();
        assert_eq!(
            schedule.plan(&mut wake, due - TimeDelta::seconds(1), start),
            Plan::Wait(Duration::from_secs(1))
        );
        assert_eq!(
            schedule.plan(&mut wake, due - TimeDelta::milliseconds(1), start + Duration::from_secs(1)),
            Plan::Wait(Duration::from_millis(1))
        );
        assert_eq!(schedule.plan(&mut wake, due, start + Duration::from_secs(1)), Plan::Check);
        Ok(())
    }

    #[test]
    fn claim_persists_last_initiation_and_concurrent_claimants_launch_once() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let last = time(22, 10, 0)?;
        let due = last + TimeDelta::minutes(10);
        save(&dir.path().join("schedule"), &Schedule { last: Some(last) })?;
        let barrier = std::sync::Barrier::new(3);
        let plans: Vec<Plan> = std::thread::scope(|scope| -> io::Result<Vec<Plan>> {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let path = dir.path();
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        claim(path, &mut Wake::default(), || (due, Instant::now()))
                    })
                })
                .collect();
            barrier.wait();
            let mut plans = Vec::new();
            for handle in handles {
                let result = handle
                    .join()
                    .map_err(|_| io::Error::other("并发领取线程崩溃"))?;
                plans.push(result?);
            }
            Ok(plans)
        })?;
        assert_eq!(
            plans.iter().filter(|plan| matches!(plan, Plan::Check)).count(),
            1,
            "并发入口同一周期只能发起一次"
        );
        assert_eq!(
            plans.iter().filter(|plan| matches!(plan, Plan::Wait(_))).count(),
            1
        );
        assert_eq!(load(&dir.path().join("schedule"))?.last, Some(due));
        let mut wake = Wake::default();
        assert_eq!(
            claim(dir.path(), &mut wake, || (
                due + TimeDelta::seconds(1),
                Instant::now()
            ))?,
            Plan::Wait(Duration::from_secs(599))
        );
        Ok(())
    }

    #[test]
    fn legacy_date_only_record_is_kept_and_first_run_waits_for_precise_baseline() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("schedule");
        let date = time(17, 0, 0)?.date_naive();
        let legacy = serde_json::to_vec(&(date, Some(date)))?;
        fs::write(&path, &legacy)?;
        assert_eq!(load(&path)?, Schedule::default());
        let now = time(18, 10, 0)?;
        let start = Instant::now();
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        assert_eq!(
            claim(dir.path(), &mut wake, || (now, start))?,
            Plan::Wait(CATCH_UP)
        );
        assert_eq!(fs::read(&path)?, legacy, "首次只按无精确时间等待，不改写旧记录");
        assert_eq!(
            claim(dir.path(), &mut wake, || (now, start + CATCH_UP))?,
            Plan::Check
        );
        assert_eq!(load(&path)?, Schedule { last: Some(now) });
        Ok(())
    }

    #[test]
    fn restart_across_midnight_keeps_remaining_and_missed_rounds_merge_once() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("schedule");
        let last = time(22, 23, 56)?;
        save(&path, &Schedule { last: Some(last) })?;
        let now = time(23, 0, 2)?;
        let start = Instant::now();
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        assert_eq!(
            claim(dir.path(), &mut wake, || (now, start))?,
            Plan::Wait(Duration::from_mins(4))
        );
        let due = now + TimeDelta::minutes(4);
        assert_eq!(
            claim(dir.path(), &mut wake, || (
                due,
                start + Duration::from_mins(4)
            ))?,
            Plan::Check
        );
        assert_eq!(load(&path)?.last, Some(due));

        let later = time(24, 15, 0)?;
        let restart = Instant::now();
        let mut wake = Wake {
            refresh: Some(restart),
            ..Wake::default()
        };
        assert_eq!(
            claim(dir.path(), &mut wake, || (later, restart))?,
            Plan::Wait(CATCH_UP)
        );
        assert_eq!(
            claim(dir.path(), &mut wake, || (later, restart + CATCH_UP))?,
            Plan::Check
        );
        assert_eq!(load(&path)?.last, Some(later));
        let mut wake = Wake::default();
        assert_eq!(
            claim(dir.path(), &mut wake, || (
                later + TimeDelta::seconds(1),
                restart + CATCH_UP
            ))?,
            Plan::Wait(Duration::from_secs(599))
        );
        Ok(())
    }

    #[test]
    fn clock_rollback_waits_for_due_and_drops_catch_up_grace() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("schedule");
        let last = time(23, 10, 0)?;
        save(&path, &Schedule { last: Some(last) })?;
        let rolled = time(23, 8, 0)?;
        let start = Instant::now();
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        let (result, logs) =
            crate::service::record_test_logs(|| claim(dir.path(), &mut wake, || (rolled, start)));
        assert_eq!(result?, Plan::Wait(Duration::from_mins(130)));
        assert!(logs.iter().any(|log| {
            log.get("event").map(String::as_str) == Some("update_schedule_clock_rollback")
        }));

        let mut schedule = Schedule { last: Some(last) };
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        let missed = time(23, 11, 20)?;
        assert_eq!(
            schedule.plan(&mut wake, missed, start),
            Plan::Wait(CATCH_UP)
        );
        let rollback_at = start + Duration::from_mins(1);
        wake.handle(ClockEvent::Changed(rollback_at));
        assert_eq!(
            schedule.plan(&mut wake, rolled, rollback_at),
            Plan::Wait(Duration::from_mins(130))
        );
        assert_eq!(
            schedule.plan(&mut wake, rolled, start + CATCH_UP),
            Plan::Wait(Duration::from_mins(130))
        );
        Ok(())
    }

    #[test]
    fn resume_after_sleep_merges_missed_rounds_and_keeps_live_grace() -> io::Result<()> {
        let last = time(22, 10, 0)?;
        let start = Instant::now();
        let mut schedule = Schedule { last: Some(last) };
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        let resume = start + Duration::from_hours(4);
        wake.handle(ClockEvent::Suspended);
        wake.handle(ClockEvent::Resumed(resume));
        assert_eq!(
            schedule.plan(&mut wake, time(22, 14, 0)?, resume),
            Plan::Wait(CATCH_UP)
        );
        assert_eq!(
            schedule.plan(&mut wake, time(22, 14, 0)?, resume + CATCH_UP),
            Plan::Check
        );

        let mut schedule = Schedule { last: Some(last) };
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        assert_eq!(
            schedule.plan(&mut wake, time(22, 11, 20)?, start),
            Plan::Wait(CATCH_UP)
        );
        wake.handle(ClockEvent::Suspended);
        let resume = start + Duration::from_mins(2);
        wake.handle(ClockEvent::Resumed(resume));
        assert_eq!(
            schedule.plan(&mut wake, time(22, 11, 22)?, resume),
            Plan::Wait(Duration::from_mins(3))
        );
        assert_eq!(
            schedule.plan(&mut wake, time(22, 11, 25)?, start + CATCH_UP),
            Plan::Check
        );

        let mut schedule = Schedule { last: Some(last) };
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        assert_eq!(
            schedule.plan(&mut wake, time(22, 11, 20)?, start),
            Plan::Wait(CATCH_UP)
        );
        wake.handle(ClockEvent::Suspended);
        let resume = start + CATCH_UP + Duration::from_secs(1);
        wake.handle(ClockEvent::Resumed(resume));
        assert_eq!(
            schedule.plan(&mut wake, time(22, 14, 0)?, resume),
            Plan::Wait(CATCH_UP)
        );
        assert_eq!(
            schedule.plan(&mut wake, time(22, 14, 0)?, resume + CATCH_UP),
            Plan::Check
        );
        Ok(())
    }

    #[test]
    fn failed_schedule_write_leaves_cycle_available_after_repair() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let staging = dir.path().join("schedule.new");
        let path = dir.path().join("schedule");
        let last = time(22, 10, 0)?;
        save(&path, &Schedule { last: Some(last) })?;
        // 先建立可恢复的旧记录，再阻塞本轮领取时的临时文件写入。
        fs::create_dir(&staging)?;
        let due = last + TimeDelta::minutes(10);
        let start = Instant::now();
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        assert!(claim(dir.path(), &mut wake, || (due, start + CATCH_UP)).is_err());
        assert_eq!(load(&path)?.last, Some(last));

        fs::remove_dir(staging)?;
        assert_eq!(
            claim(dir.path(), &mut wake, || (due, start + CATCH_UP))?,
            Plan::Check
        );
        assert_eq!(load(&path)?.last, Some(due));
        Ok(())
    }

    #[test]
    fn wake_events_cover_stop_and_intake_resume() {
        let mut wake = Wake::default();
        wake.handle(ClockEvent::IntakeResumed);
        assert!(!wake.suspended && !wake.stopped && wake.pending.is_none());
        let at = Instant::now();
        wake.handle(ClockEvent::Resumed(at));
        assert_eq!(wake.refresh, Some(at));
        assert!(!wake.suspended);
        wake.handle(ClockEvent::Stop);
        assert!(wake.stopped);
    }

    #[test]
    fn schedule_file_load_save_round_trip_and_corruption() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("schedule");
        assert_eq!(load(&path)?, Schedule::default());
        let first = time(22, 10, 0)?;
        save(&path, &Schedule { last: Some(first) })?;
        assert_eq!(load(&path)?, Schedule { last: Some(first) });
        let later = time(22, 11, 0)?;
        save(&path, &Schedule { last: Some(later) })?;
        assert_eq!(load(&path)?.last, Some(later));
        assert!(!dir.path().join("schedule.new").exists());

        fs::write(
            &path,
            serde_json::to_vec(&(first.date_naive(), None::<NaiveDate>))?,
        )?;
        assert_eq!(load(&path)?, Schedule::default());
        fs::write(&path, b"not json")?;
        assert!(load(&path).is_err());
        let directory = dir.path().join("schedule-dir");
        fs::create_dir(&directory)?;
        assert!(load(&directory).is_err());
        Ok(())
    }

    #[test]
    fn updates_channels_are_pure_without_launching_checks() {
        let (clock, events) = mpsc::channel();
        let updates = Updates {
            check: Arc::new(Check::default()),
            clock,
        };
        assert!(!updates.active());
        assert!(!updates.pause(), "未接单检查时 pause 返回 false");
        assert!(updates.check.begin_install().is_err(), "暂停接单时提示窗不能另起安装器");
        assert_eq!(
            updates.check_now_with(no_new_check),
            Err("后台正在退出，未开始检查更新".to_string())
        );
        updates.resume();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            ClockEvent::IntakeResumed
        ));
        let launch = updates.check.begin_install().unwrap();
        assert!(updates.pause(), "退出确认应计入尚未完成的安装启动");
        assert!(updates.active());
        drop(launch);
        assert!(!updates.active());
        updates.cancel_active();
        assert!(updates.check.cancel.load(Ordering::Acquire));
        updates.stop();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            ClockEvent::Stop
        ));
    }

    #[test]
    fn automatic_ready_hands_version_to_background_prompt_and_manual_never_prompts() {
        let (updates, _) = Updates::accepting();
        let mut shown = None;
        assert!(updates.check.submit(true, |_, _| Ok(())).unwrap().is_some());
        let ((), logs) = crate::service::record_test_logs(|| {
            updates.check.finish(Some("1.2.3".into()), |version| shown = Some(version));
        });
        assert_eq!(shown.as_deref(), Some("1.2.3"));
        assert!(logs.iter().any(|log| {
            log.get("event").map(String::as_str) == Some("update_auto_ready")
                && log.get("version").map(String::as_str) == Some("1.2.3")
        }));
        assert!(updates.check.submit(true, |_, _| Ok(())).unwrap().is_some());
        updates.check.finish(None, |_| panic!("未就绪不能弹窗"));
        assert!(updates.check.submit(false, |_, _| Ok(())).unwrap().is_some());
        updates.check.finish(Some("9.9.9".into()), |_| panic!("手动检查不触发后台提醒"));
    }

    #[test]
    fn due_automatic_check_reuses_manual_result_for_its_reminder() {
        let (updates, _) = Updates::accepting();
        let mut operation = None;
        let manual = updates.check.submit(false, |_, id| {
            operation = Some(id.to_owned());
            Ok(())
        }).unwrap();
        let automatic = updates.check.submit(true, |_, _| panic!("应复用手动检查")).unwrap();
        assert_eq!(manual, automatic);
        assert_eq!(manual, operation);
        let mut displayed = None;
        updates.check.finish(Some("2.0.0".into()), |version| displayed = Some(version));
        assert_eq!(displayed.as_deref(), Some("2.0.0"));
        assert!(!updates.active());
    }

    #[test]
    fn active_check_is_coalesced_pause_refuses_intake_and_spawn_failure_can_retry() {
        let check = Arc::new(Check::default());
        let (clock, events) = mpsc::channel();
        let updates = Updates {
            check: Arc::clone(&check),
            clock,
        };
        assert!(!check.launch_with(|_| panic!("暂停期间不能启动")).unwrap());
        updates.resume();
        assert!(matches!(events.try_recv(), Ok(ClockEvent::IntakeResumed)));
        assert!(check
            .launch_with(|_| Err(io::Error::other("线程资源不足")))
            .unwrap_err()
            .contains("线程资源不足"));
        assert!(!updates.active());
        let mut running = None;
        assert!(check
            .launch_with(|job| {
                running = Some(job);
                Ok(())
            })
            .unwrap());
        assert!(
            updates.check_now_with(no_new_check).is_ok(),
            "进行中的检查合并，不创建新请求"
        );
        assert!(updates.pause(), "正在退出时必须看到仍活跃的检查");
        assert!(
            updates.check_now_with(no_new_check).is_err(),
            "暂停优先于合并"
        );
        updates.cancel_active();
        assert!(running.unwrap().cancel.load(Ordering::Acquire));
    }

    #[test]
    fn completing_cancelled_check_releases_activity_and_next_check_starts_uncancelled() {
        let (updates, _) = Updates::accepting();
        let mut outstanding = None;
        assert!(updates
            .check
            .launch_with(|check| {
                outstanding = Some(check);
                Ok(())
            })
            .unwrap());
        assert!(updates.pause());
        updates.cancel_active();
        assert!(updates.active(), "仅发出取消不能假称检查已停止");
        outstanding
            .take()
            .unwrap()
            .run(|cancel| assert!(cancel.load(Ordering::Acquire)));
        assert!(!updates.active());
        assert!(updates.check_now_with(no_new_check).is_err());
        updates.resume();
        assert!(updates
            .check
            .launch_with(|check| {
                outstanding = Some(check);
                Ok(())
            })
            .unwrap());
        outstanding
            .unwrap()
            .run(|cancel| assert!(!cancel.load(Ordering::Acquire)));
        assert!(!updates.active());
    }

    #[test]
    fn declining_exit_resumes_update_intake_and_tray_loss_does_not_stop_updates() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut service, work, _) = service_fixture(dir.path());
        let (updates, clock) = Updates::accepting();
        let mut running = None;
        assert!(updates
            .check
            .launch_with(|job| {
                running = Some(job);
                Ok(())
            })
            .map_err(io::Error::other)?);
        assert!(updates.pause());
        service.updates = Some(updates);
        service.exit_preparing = true;

        service.handle(Command::ExitCoordinated(Ok(None)));
        assert!(!service.intake_paused());
        assert!(matches!(work.try_recv(), Ok(Work::ResumeKeepalive)));
        assert!(matches!(clock.try_recv(), Ok(ClockEvent::IntakeResumed)));
        let updates = service.updates.as_ref().unwrap();
        assert!(updates
            .check
            .launch_with(|_| panic!("拒绝退出后应继续当前检查，而不是启动另一项"))
            .map_err(io::Error::other)?);
        let running = running.unwrap();
        assert!(!running.cancel.load(Ordering::Acquire));

        service.handle(Command::TrayStopped);
        assert!(matches!(clock.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(!running.cancel.load(Ordering::Acquire));
        assert!(service
            .updates
            .as_ref()
            .unwrap()
            .check_now_with(no_new_check)
            .is_ok());

        service.stop_updates();
        assert!(matches!(clock.try_recv(), Ok(ClockEvent::Stop)));
        let updates = service.updates.as_ref().unwrap();
        assert_eq!(
            updates.check_now_with(no_new_check),
            Err("后台正在退出，未开始检查更新".into())
        );
        assert!(updates.active());
        running.run(|cancel| assert!(cancel.load(Ordering::Acquire)));
        assert!(!updates.active());
        Ok(())
    }

    #[test]
    fn suspended_scheduler_does_not_claim_and_channel_shutdown_never_launches() {
        let (send, receive) = mpsc::channel();
        send.send(ClockEvent::Suspended).unwrap();
        drop(send);
        dispatch_schedule(
            &receive,
            Instant::now(),
            |_| panic!("休眠期间不能领取更新槽位"),
            || panic!("休眠期间不能开始更新查询"),
        )
        .unwrap();
    }

    #[test]
    fn uninstalled_worker_does_not_touch_update_directory_and_corrupt_schedule_fails_closed(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("worker.exe");
        let (_, events) = mpsc::channel();
        let due = time(22, 10, 0)?;
        let started = Instant::now();
        let (result, logs) = crate::service::record_test_logs(|| {
            schedule_installation(
                Ok(exe.clone()),
                || panic!("未安装时不能访问更新目录"),
                &events,
                started,
                || (due, started),
                || panic!("未安装时禁止更新检查"),
            )
        });
        assert_eq!(result, Ok(()));
        assert!(logs.iter().any(|log| {
            log.get("event").map(String::as_str) == Some("update_schedule_disabled")
        }));
        fs::write(dir.path().join("update-installed"), b"")?;
        let schedule = dir.path().join("schedule");
        fs::write(&schedule, b"!")?;
        assert!(schedule_installation(
            Ok(exe),
            || Ok(dir.path().to_path_buf()),
            &events,
            started,
            || (due, started),
            || panic!("调度状态损坏不能开始更新"),
        )
        .is_err());
        assert_eq!(fs::read(schedule)?, b"!");
        Ok(())
    }

    #[test]
    fn deferred_slot_is_dispatched_on_resume_without_claiming_again() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let last = time(22, 10, 0)?;
        save(&dir.path().join("schedule"), &Schedule { last: Some(last) })?;
        let due = last + TimeDelta::minutes(10);
        let started = Instant::now();
        let (send, receive) = mpsc::channel();
        let mut launched = 0;
        let mut claimed = false;
        dispatch_schedule(
            &receive,
            started,
            |wake| {
                assert!(!claimed, "恢复时应再次派发既有周期，而不是重新领取");
                claimed = true;
                claim(dir.path(), wake, || (due, started + CATCH_UP))
                    .map_err(|error| error.to_string())
            },
            || {
                launched += 1;
                if launched == 1 {
                    send.send(ClockEvent::IntakeResumed)
                        .map_err(|error| error.to_string())?;
                    Ok(false)
                } else {
                    send.send(ClockEvent::Stop)
                        .map_err(|error| error.to_string())?;
                    Ok(true)
                }
            },
        )
        .map_err(io::Error::other)?;
        assert_eq!(launched, 2);
        assert_eq!(load(&dir.path().join("schedule"))?.last, Some(due));
        Ok(())
    }

    #[test]
    fn failed_launch_still_consumes_the_cycle_and_waits_ten_minutes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let last = time(22, 10, 0)?;
        save(&dir.path().join("schedule"), &Schedule { last: Some(last) })?;
        let due = last + TimeDelta::minutes(10);
        let started = Instant::now();
        let (send, receive) = mpsc::channel();
        let mut launches = 0;
        let mut plans = Vec::new();
        dispatch_schedule(
            &receive,
            started,
            |wake| {
                assert!(plans.len() < 2, "已结算的周期不可重复派发");
                let plan = claim(dir.path(), wake, || (due, started + CATCH_UP))
                    .map_err(|error| error.to_string())?;
                let waiting = matches!(plan, Plan::Wait(_));
                plans.push(plan);
                if waiting {
                    send.send(ClockEvent::Stop)
                        .map_err(|error| error.to_string())?;
                    Ok(Plan::Wait(Duration::from_secs(1)))
                } else {
                    Ok(Plan::Check)
                }
            },
            || {
                launches += 1;
                match launches {
                    1 => {
                        send.send(ClockEvent::IntakeResumed)
                            .map_err(|error| error.to_string())?;
                        Ok(false)
                    }
                    2 => Err("无法创建线程".into()),
                    _ => panic!("失败的派发已消耗本周期"),
                }
            },
        )
        .map_err(io::Error::other)?;
        assert_eq!(launches, 2);
        assert_eq!(plans, [Plan::Check, Plan::Wait(Duration::from_mins(10))]);
        assert_eq!(load(&dir.path().join("schedule"))?.last, Some(due));
        Ok(())
    }

    #[test]
    fn scheduler_stops_deferred_claim_when_admission_channel_closes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (send, receive) = mpsc::channel::<ClockEvent>();
        drop(send);
        let last = time(22, 9, 0)?;
        let now = last + TimeDelta::minutes(10);
        let started = Instant::now();
        save(&dir.path().join("schedule"), &Schedule { last: Some(last) })?;
        let mut launches = 0;
        dispatch_schedule(
            &receive,
            started,
            |wake| {
                claim(dir.path(), wake, || (now, started + CATCH_UP))
                    .map_err(|error| error.to_string())
            },
            || {
                launches += 1;
                Ok(false)
            },
        )
        .map_err(io::Error::other)?;
        assert_eq!(launches, 1);
        assert_eq!(load(&dir.path().join("schedule"))?.last, Some(now));
        Ok(())
    }

    #[test]
    fn installed_schedule_waits_for_exit_intake_and_shares_cancellation_with_manual_check(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("worker.exe");
        let marker = dir.path().join("update-installed");
        fs::write(&marker, b"")?;
        let due = time(22, 10, 0)?;
        let start = Instant::now();
        let (updates, events) = Updates::accepting();
        assert!(!updates.pause());

        let mut launches = 0;
        let mut running = None;
        updates.start_with(events, start, |events, check, start| {
            run_schedule(
                events,
                start,
                Ok(exe),
                || Ok(dir.path().to_path_buf()),
                || (due, start + CATCH_UP),
                || {
                    launches += 1;
                    assert!(launches <= 2, "只能补派发一次既有周期");
                    let accepted = check.launch_with(|job| {
                        running = Some(job);
                        Ok(())
                    })?;
                    if launches == 1 {
                        assert!(!accepted && running.is_none());
                        updates.resume();
                    } else {
                        assert!(accepted);
                        updates
                            .clock()
                            .send(ClockEvent::Stop)
                            .map_err(|error| error.to_string())?;
                    }
                    Ok(accepted)
                },
            );
            Ok(())
        });
        assert_eq!(launches, 2);
        assert_eq!(load(&dir.path().join("schedule"))?.last, Some(due));
        updates
            .check_now_with(|check| check.launch_with(|_| panic!("已有自动检查，不能重复启动")))
            .map_err(io::Error::other)?;
        assert!(updates.pause());
        updates.cancel_active();
        running
            .unwrap()
            .run(|cancel| assert!(cancel.load(Ordering::Acquire)));
        assert!(!updates.active());
        Ok(())
    }

    #[test]
    fn scheduled_thread_persists_claim_before_launching_a_cancellable_check() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("worker.exe");
        let marker = dir.path().join("update-installed");
        fs::write(&marker, b"")?;
        let due = time(22, 10, 0)?;
        let directory = dir.path().to_path_buf();
        let (updates, events) = Updates::new().unwrap();
        let clock = updates.clock();
        let (entered, entry) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (observed, result) = mpsc::channel();
        let (reported, report) = mpsc::channel();
        let mut work = Some((entered, released, observed));

        updates.start_schedule(
            events,
            move || Ok(exe),
            move || Ok(directory),
            move || (due, Instant::now() + CATCH_UP),
            move |check| {
                let (entered, released, observed) = work.take().expect("周期不能重复启动更新检查");
                let persisted = load(&dir.path().join("schedule")).map_err(|e| e.to_string())?;
                clock.send(ClockEvent::Stop).map_err(|e| e.to_string())?;
                check.launch(move |cancel| {
                    if entered.send(persisted).is_ok() && released.recv().is_ok() {
                        let _ = observed.send(cancel.load(Ordering::Acquire));
                    }
                })
            },
            move || reported.send(()).unwrap(),
        );

        assert_eq!(
            entry.recv_timeout(Duration::from_secs(3)).unwrap(),
            Schedule { last: Some(due) }
        );
        report.recv_timeout(Duration::from_secs(3)).expect("使用上报不应等待更新下载完成");
        assert!(updates.pause(), "运行中的后台检查必须出现在暂停状态里");
        updates.cancel_active();
        release.send(()).unwrap();
        assert!(result.recv_timeout(Duration::from_secs(3)).unwrap());
        Ok(())
    }

    #[test]
    fn scheduler_rechecks_due_work_after_timer_and_stops_after_receiver_disconnect() {
        let (sender, events) = mpsc::channel();
        let mut sender = Some(sender);
        let mut claimed = 0;
        let launched = std::cell::Cell::new(0);
        dispatch_schedule(
            &events,
            Instant::now(),
            |_| {
                claimed += 1;
                match claimed {
                    1 => Ok(Plan::Wait(Duration::ZERO)),
                    2 => Ok(Plan::Check),
                    3 => Ok(Plan::Wait(Duration::from_mins(10))),
                    _ => panic!("关闭接收通道后不可再访问状态"),
                }
            },
            || {
                launched.set(launched.get() + 1);
                drop(sender.take());
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!((claimed, launched.get()), (3, 1));
    }

    #[test]
    fn timezone_clock_is_persisted_as_utc() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let zone = FixedOffset::east_opt(8 * 3_600).ok_or_else(|| io::Error::other("无效时区"))?;
        let instant = time(22, 10, 0)?;
        let start = Instant::now();
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        let local = instant.with_timezone(&zone);
        assert_eq!(
            claim(dir.path(), &mut wake, || (local, start + CATCH_UP))?,
            Plan::Check
        );
        assert_eq!(load(&dir.path().join("schedule"))?.last, Some(instant));
        Ok(())
    }

    #[test]
    fn refusing_atomic_replacement_keeps_previous_schedule_and_allows_retry() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("schedule");
        let old = time(22, 10, 0)?;
        let next = time(22, 11, 0)?;
        save(&path, &Schedule { last: Some(old) })?;
        let in_use = OpenOptions::new().read(true).share_mode(0).open(&path)?;
        assert!(save(&path, &Schedule { last: Some(next) }).is_err());
        drop(in_use);
        assert_eq!(load(&path)?.last, Some(old));
        save(&path, &Schedule { last: Some(next) })?;
        assert_eq!(load(&path)?.last, Some(next));
        Ok(())
    }

    #[test]
    fn scheduler_start_failures_are_distinguished_and_leave_manual_checks_available() {
        let (updates, events) = Updates::accepting();
        let start = Instant::now();
        let (_, logs) = crate::service::record_test_logs(|| {
            updates.start_with(events, start, |_, _, _| {
                Err(io::Error::other("线程资源不足"))
            });
            let (_, events) = mpsc::channel();
            run_schedule::<Utc>(
                events,
                start,
                Err(io::Error::other("找不到服务路径")),
                || panic!("找不到程序时不能访问更新目录"),
                || panic!("找不到程序时不能申请更新时段"),
                || panic!("调度初始化失败不能检查更新"),
            );
        });
        for (event, reason) in [
            ("update_schedule_spawn_failed", "线程资源不足"),
            ("update_schedule_stopped", "找不到服务路径"),
        ] {
            assert!(logs.iter().any(|log| {
                log.get("event").is_some_and(|value| value == event)
                    && log.get("error").is_some_and(|value| value.contains(reason))
            }));
        }
        assert!(!updates.active());
        let mut manual = None;
        updates
            .check_now_with(|check| {
                check.launch_with(|check| {
                    manual = Some(check);
                    Ok(())
                })
            })
            .unwrap();
        manual
            .unwrap()
            .run(|cancel| assert!(!cancel.load(Ordering::Acquire)));
        assert!(!updates.active());
    }

    #[test]
    fn missing_executable_and_unusable_update_directory_stop_admission() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("worker.exe");
        fs::write(dir.path().join("update-installed"), b"")?;
        let (_, events) = mpsc::channel();
        let invalid_location = schedule_installation::<Utc>(
            Err(io::Error::other("找不到服务路径")),
            || panic!("找不到程序时不能访问目录"),
            &events,
            Instant::now(),
            || panic!("找不到程序时不能领取周期"),
            || panic!("找不到程序时不能检查更新"),
        );
        assert_eq!(invalid_location, Err("找不到服务路径".into()));

        let read_only_directory = schedule_installation::<Utc>(
            Ok(exe),
            || Err("无法初始化更新目录".into()),
            &events,
            Instant::now(),
            || panic!("目录不可用时不能领取周期"),
            || panic!("目录不可用时不能检查更新"),
        );
        assert_eq!(read_only_directory, Err("无法初始化更新目录".into()));
        assert!(!dir.path().join("schedule").exists());
        Ok(())
    }

    #[test]
    fn installation_marker_must_be_regular_and_invalid_schedule_is_not_replaced() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("update-installed");
        assert_eq!(installed_at(&marker).unwrap(), None);
        fs::create_dir(&marker)?;
        assert!(installed_at(&marker).unwrap_err().contains("标记无效"));
        fs::remove_dir(&marker)?;
        fs::write(&marker, b"")?;
        let modified = DateTime::<Utc>::from(fs::metadata(&marker)?.modified()?);
        assert_eq!(installed_at(&marker).unwrap(), Some(modified));

        let path = dir.path().join("schedule");
        fs::write(&path, b"[")?;
        let due = time(22, 10, 0)?;
        assert!(claim(dir.path(), &mut Wake::default(), || (
            due,
            Instant::now()
        ))
        .is_err());
        assert_eq!(fs::read(path)?, b"[");
        Ok(())
    }
}
