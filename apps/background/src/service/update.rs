use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, LocalResult, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc};
use jchtools_foundation::{background_runtime::{publish, Status}, tool_catalog::CapabilityKey};
use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};

const CATCH_UP: Duration = Duration::from_mins(5);

pub(super) enum ClockEvent {
    Suspended,
    Resumed(Instant),
    Changed(Instant),
    IntakeResumed,
    Stop,
}

#[derive(Default)]
struct Check {
    cancel: AtomicBool,
    state: Mutex<CheckState>,
}

#[derive(Default)]
struct CheckState {
    accepting: bool,
    active: bool,
}

impl Check {
    fn state(&self) -> std::sync::MutexGuard<'_, CheckState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 返回 false 表示暂停期间未接单，调度线程恢复后再补做。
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

    fn run(&self, check: impl FnOnce(&AtomicBool)) {
        check(&self.cancel);
        self.state().active = false;
    }

    fn launch_with(
        self: &Arc<Self>,
        launch: impl FnOnce(Arc<Self>) -> io::Result<()>,
    ) -> Result<bool, String> {
        let mut state = self.state();
        if !state.accepting {
            return Ok(false);
        }
        if state.active {
            return Ok(true);
        }
        state.active = true;
        self.cancel.store(false, Ordering::Release);
        if let Err(error) = launch(Arc::clone(self)) {
            state.active = false;
            return Err(format!("无法启动后台更新检查：{error}"));
        }
        Ok(true)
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
            |check| check.launch(jchtools_assets::app_update::automatic),
        );
    }

    fn start_schedule<Z: TimeZone>(
        &self,
        events: mpsc::Receiver<ClockEvent>,
        executable: impl FnOnce() -> io::Result<std::path::PathBuf> + Send + 'static,
        directory: impl FnOnce() -> Result<std::path::PathBuf, String> + Send + 'static,
        clock: impl FnMut() -> (DateTime<Z>, Instant) + Send + 'static,
        mut launch: impl FnMut(&Arc<Check>) -> Result<bool, String> + Send + 'static,
    ) {
        self.start_with(events, Instant::now(), |events, check, started| {
            std::thread::Builder::new()
                .name("jchtools-update-schedule".into())
                .spawn(move || {
                    run_schedule(events, started, executable(), directory, clock, || {
                        launch(&check)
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

    pub(super) fn check_now(&self) -> Result<(), String> {
        self.check_now_with(|check| check.launch(jchtools_assets::app_update::automatic))
    }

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
        state.active
    }

    pub(super) fn resume(&self) {
        self.check.state().accepting = true;
        let _ = self.clock.send(ClockEvent::IntakeResumed);
    }

    pub(super) fn cancel_active(&self) {
        self.check.cancel.store(true, Ordering::Release);
    }

    pub(super) fn active(&self) -> bool {
        self.check.state().active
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
    let Some(installed) = installed_at(&exe.with_file_name("update-installed"))? else {
        publish(CapabilityKey::Updates, Status::Disabled, Some("当前运行目录不属于正式安装"));
        return Ok(());
    };
    let dir = directory()?;
    publish(CapabilityKey::Updates, Status::Ready, None);
    dispatch_schedule(
        events,
        started,
        |wake| claim(&dir, wake, installed, &mut clock).map_err(|error| error.to_string()),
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
            claim(&mut wake)?
        };
        match plan {
            Plan::Check => match launch() {
                Ok(true) => deferred = false,
                Ok(false) => {
                    deferred = true;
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Schedule {
    handled: Option<NaiveDate>,
    attempted: Option<NaiveDate>,
}

impl Schedule {
    fn plan<Z: TimeZone>(
        &mut self,
        wake: &mut Wake,
        now: DateTime<Z>,
        monotonic: Instant,
        installed: DateTime<Utc>,
    ) -> Plan {
        let zone = now.timezone();
        let today = now.date_naive();
        let (latest, next) = match point(&zone, today) {
            Some(point) if point <= now => (Some(point), None),
            next => (
                std::iter::successors(today.pred_opt(), |date| date.pred_opt())
                    .find_map(|date| point(&zone, date)),
                next,
            ),
        };
        let refresh = wake.refresh.take();
        if let Some(slot) = latest.filter(|slot| {
            slot.with_timezone(&Utc) >= installed
                && self
                    .handled
                    .is_none_or(|handled| slot.date_naive() > handled)
        }) {
            let date = slot.date_naive();
            if self.attempted.is_some_and(|attempted| attempted >= date) {
                // 之前已在此次计划日尝试（可能是更早时点的补查）。
                self.handled = Some(date);
            } else {
                if let Some(deadline) = wake.pending.or_else(|| refresh.map(|at| at + CATCH_UP)) {
                    if deadline > monotonic {
                        wake.pending = Some(deadline);
                        return Plan::Wait(deadline.duration_since(monotonic));
                    }
                }
                self.handled = Some(date);
                self.attempted = Some(today);
                wake.pending = None;
                return Plan::Check;
            }
        }
        wake.pending = None;
        let next = next.or_else(|| {
            std::iter::successors(today.succ_opt(), |date| date.succ_opt())
                .find_map(|date| point(&zone, date))
        });
        Plan::Wait(next.map_or(Duration::MAX, |time| {
            time.signed_duration_since(now).to_std().unwrap_or_default()
        }))
    }
}

fn point<Z: TimeZone>(zone: &Z, date: NaiveDate) -> Option<DateTime<Z>> {
    point_with(date, |local| zone.from_local_datetime(local))
}

fn point_with<Z: TimeZone>(
    date: NaiveDate,
    resolve: impl Fn(&NaiveDateTime) -> LocalResult<DateTime<Z>>,
) -> Option<DateTime<Z>> {
    let mut local = date.and_hms_opt(17, 15, 0)?;
    while local.date() == date {
        // 时间回拨导致的重叠只取首次；跳过的本地时间顺延至当日首个有效点。
        if let Some(time) = resolve(&local).earliest() {
            return Some(time);
        }
        local = local.checked_add_signed(TimeDelta::minutes(1))?;
    }
    None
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
            let (handled, attempted) =
                serde_json::from_reader::<_, (NaiveDate, Option<NaiveDate>)>(file)?;
            Ok(Schedule {
                handled: Some(handled),
                attempted,
            })
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Schedule::default()),
        Err(error) => Err(error),
    }
}

fn save(path: &Path, handled: NaiveDate, attempted: Option<NaiveDate>) -> io::Result<()> {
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
    file.write_all(&serde_json::to_vec(&(handled, attempted))?)?;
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
    installed: DateTime<Utc>,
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
    let previous = load(&path)?;
    let mut next = previous;
    // 读取与实际领取之间的时钟、日期和状态均在同一把跨进程锁下判定。
    let (now, monotonic) = clock();
    let plan = next.plan(wake, now, monotonic, installed);
    if let Some(handled) = next.handled.filter(|_| next != previous) {
        save(&path, handled, next.attempted)?;
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn time(day: u32, hour: u32, minute: u32) -> io::Result<DateTime<Utc>> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, minute, 0)
            .single()
            .ok_or_else(|| io::Error::other("无效测试时间"))
    }

    fn no_new_check(check: &Arc<Check>) -> Result<bool, String> {
        check.launch_with(|_| panic!("不能启动新的更新检查"))
    }

    #[test]
    fn first_install_waits_for_local_17_15() -> io::Result<()> {
        let zone = FixedOffset::east_opt(8 * 3_600).ok_or_else(|| io::Error::other("无效时区"))?;
        let installed = time(17, 8, 0)?;
        let start = Instant::now();
        let mut wake = Wake {
            refresh: Some(start),
            ..Wake::default()
        };
        let mut state = Schedule::default();
        assert_eq!(
            state.plan(&mut wake, installed.with_timezone(&zone), start, installed),
            Plan::Wait(Duration::from_mins(75))
        );
        assert_eq!(
            state.plan(
                &mut wake,
                time(17, 9, 15)?.with_timezone(&zone),
                start + Duration::from_mins(75),
                installed,
            ),
            Plan::Check
        );
        Ok(())
    }

    #[test]
    fn resume_after_old_catchup_deadline_gets_full_grace_again() -> io::Result<()> {
        let installed = time(17, 9, 0)?;
        let due = time(17, 20, 0)?;
        let started = Instant::now();
        let mut wake = Wake {
            refresh: Some(started),
            ..Wake::default()
        };
        let mut schedule = Schedule::default();
        assert_eq!(
            schedule.plan(&mut wake, due, started, installed),
            Plan::Wait(CATCH_UP)
        );
        wake.handle(ClockEvent::Suspended);
        let resumed = started + CATCH_UP + Duration::from_secs(1);
        wake.handle(ClockEvent::Resumed(resumed));
        assert_eq!(
            schedule.plan(&mut wake, due, resumed, installed),
            Plan::Wait(CATCH_UP)
        );
        assert_eq!(
            schedule.plan(&mut wake, due, resumed + CATCH_UP, installed),
            Plan::Check
        );
        Ok(())
    }

    #[test]
    fn resume_waits_five_minutes_and_merges_next_point() -> io::Result<()> {
        let installed = time(10, 0, 0)?;
        let resume = Instant::now();
        let mut state = Schedule::default();
        let mut wake = Wake::default();
        wake.handle(ClockEvent::Suspended);
        wake.handle(ClockEvent::Resumed(resume));
        assert_eq!(
            state.plan(&mut wake, time(17, 17, 13)?, resume, installed),
            Plan::Wait(CATCH_UP)
        );
        let elapsed = Duration::from_mins(2);
        wake.handle(ClockEvent::Changed(resume + elapsed));
        assert_eq!(
            state.plan(&mut wake, time(17, 17, 15)?, resume + elapsed, installed),
            Plan::Wait(CATCH_UP - elapsed)
        );
        assert_eq!(
            state.plan(&mut wake, time(17, 17, 18)?, resume + CATCH_UP, installed),
            Plan::Check
        );
        assert_eq!(state.handled, Some(time(17, 17, 15)?.date_naive()));
        assert_eq!(state.attempted, state.handled);
        Ok(())
    }

    #[test]
    fn restart_after_unsuccessful_cross_midnight_attempt_does_not_retry() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let installed = time(10, 0, 0)?;
        let startup = Instant::now();
        let mut wake = Wake {
            refresh: Some(startup),
            ..Wake::default()
        };
        let first = time(17, 23, 58)?;
        let attempt = time(18, 0, 3)?;
        assert_eq!(
            claim(dir.path(), &mut wake, installed, || (first, startup))?,
            Plan::Wait(CATCH_UP)
        );
        assert_eq!(
            claim(dir.path(), &mut wake, installed, || (
                attempt,
                startup + CATCH_UP
            ))?,
            Plan::Check
        );
        // 进程尚未发出请求便退出也已经计次；重启后读取真实调度文件。
        let persisted = load(&dir.path().join("schedule"))?;
        assert_eq!(persisted.handled, Some(first.date_naive()));
        assert_eq!(persisted.attempted, Some(attempt.date_naive()));

        // 当日 17:15 若在关机中，下次启动也不为已用额度的日期补查。
        let restart = startup + Duration::from_hours(26);
        let mut wake = Wake {
            refresh: Some(restart),
            ..Wake::default()
        };
        let next = time(19, 1, 58)?;
        assert_eq!(
            claim(dir.path(), &mut wake, installed, || (next, restart))?,
            Plan::Wait(Duration::from_mins(15 * 60 + 17))
        );
        let rolled_back = time(17, 20, 0)?;
        wake.handle(ClockEvent::Changed(restart));
        assert_eq!(
            claim(dir.path(), &mut wake, installed, || (rolled_back, restart))?,
            Plan::Wait(Duration::from_mins(21 * 60 + 15))
        );
        assert_eq!(
            load(&dir.path().join("schedule"))?.handled,
            Some(attempt.date_naive())
        );
        Ok(())
    }

    #[test]
    fn failed_schedule_write_leaves_the_slot_available_after_repair() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let staging = dir.path().join("schedule.new");
        let path = dir.path().join("schedule");
        fs::create_dir(&staging)?;
        let installed = time(17, 16, 0)?;
        let due = time(17, 17, 15)?;
        let now = Instant::now();
        let mut wake = Wake::default();
        assert!(claim(dir.path(), &mut wake, installed, || (due, now)).is_err());
        assert_eq!(load(&path)?, Schedule::default());

        fs::remove_dir(staging)?;
        assert_eq!(
            claim(dir.path(), &mut wake, installed, || (due, now))?,
            Plan::Check
        );
        assert_eq!(
            load(&path)?,
            Schedule {
                handled: Some(due.date_naive()),
                attempted: Some(due.date_naive()),
            }
        );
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
    fn plan_settles_attempted_slot_without_rechecking() -> io::Result<()> {
        let installed = time(10, 0, 0)?;
        let mut state = Schedule {
            handled: Some(time(16, 0, 0)?.date_naive()),
            attempted: Some(time(17, 0, 0)?.date_naive()),
        };
        let now = time(17, 18, 0)?;
        let plan = state.plan(&mut Wake::default(), now, Instant::now(), installed);
        // 今日槽位此前已尝试（额度已用）：只结算 handled，等明日 17:15。
        assert_eq!(plan, Plan::Wait(Duration::from_mins(23 * 60 + 15)));
        assert_eq!(state.handled, Some(time(17, 17, 15)?.date_naive()));
        assert_eq!(state.attempted, Some(time(17, 0, 0)?.date_naive()));
        Ok(())
    }

    #[test]
    fn schedule_file_load_save_round_trip_and_corruption() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("schedule");
        assert_eq!(load(&path)?, Schedule::default());
        let handled = time(17, 0, 0)?.date_naive();
        let attempted = time(18, 0, 0)?.date_naive();
        save(&path, handled, Some(attempted))?;
        assert_eq!(
            load(&path)?,
            Schedule {
                handled: Some(handled),
                attempted: Some(attempted),
            }
        );
        // 覆盖写：staging 被替换目标吸收，不残留 .new。
        let later = time(19, 0, 0)?.date_naive();
        save(&path, later, None)?;
        assert_eq!(load(&path)?.handled, Some(later));
        assert!(!dir.path().join("schedule.new").exists());
        // 损坏内容是真实 I/O 错误，不吞成默认。
        fs::write(&path, b"not json")?;
        assert!(load(&path).is_err());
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
        assert_eq!(
            updates.check_now_with(no_new_check),
            Err("后台正在退出，未开始检查更新".to_string())
        );
        updates.resume();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            ClockEvent::IntakeResumed
        ));
        updates.cancel_active();
        assert!(updates.check.cancel.load(Ordering::Acquire));
        updates.stop();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            ClockEvent::Stop
        ));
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
    fn declining_exit_resumes_check_intake_but_tray_stop_cancels_the_active_check() -> io::Result<()>
    {
        use crate::service::{service_fixture, Command, Work};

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
        let due = time(17, 17, 15)?;
        let started = Instant::now();
        assert_eq!(
            schedule_installation(
                Ok(exe.clone()),
                || panic!("未安装时不能访问更新目录"),
                &events,
                started,
                || (due, started),
                || panic!("未安装时禁止更新检查"),
            ),
            Ok(())
        );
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
        let installed = time(17, 10, 0)?;
        let due = time(17, 17, 15)?;
        let started = Instant::now();
        let (send, receive) = mpsc::channel();
        let mut launched = 0;
        let mut claimed = false;
        dispatch_schedule(
            &receive,
            started,
            |wake| {
                assert!(!claimed, "恢复时应再次派发既有槽位，而不是重新领取");
                claimed = true;
                claim(dir.path(), wake, installed, || (due, started + CATCH_UP))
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
        assert_eq!(
            load(&dir.path().join("schedule"))?.attempted,
            Some(due.date_naive())
        );
        Ok(())
    }

    #[test]
    fn failed_spawn_releases_deferred_dispatch_and_does_not_repeat_consumed_slot() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let installed = time(17, 10, 0)?;
        let due = time(17, 17, 15)?;
        let started = Instant::now();
        let (send, receive) = mpsc::channel();
        let mut launches = 0;
        let mut plans = Vec::new();
        dispatch_schedule(
            &receive,
            started,
            |wake| {
                assert!(plans.len() < 2, "已结算的槽位不可重复派发");
                let plan = claim(dir.path(), wake, installed, || (due, started + CATCH_UP))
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
                    _ => panic!("失败的派发已消耗本次额度"),
                }
            },
        )
        .map_err(io::Error::other)?;
        assert_eq!(launches, 2);
        assert_eq!(plans, [Plan::Check, Plan::Wait(Duration::from_hours(24))]);
        assert_eq!(
            load(&dir.path().join("schedule"))?,
            Schedule {
                handled: Some(due.date_naive()),
                attempted: Some(due.date_naive()),
            }
        );
        Ok(())
    }

    #[test]
    fn scheduler_stops_deferred_claim_when_admission_channel_closes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (send, receive) = mpsc::channel::<ClockEvent>();
        drop(send);
        let installed = time(17, 9, 0)?;
        let now = time(17, 18, 0)?;
        let started = Instant::now();
        let mut launches = 0;
        dispatch_schedule(
            &receive,
            started,
            |wake| {
                claim(dir.path(), wake, installed, || (now, started + CATCH_UP))
                    .map_err(|error| error.to_string())
            },
            || {
                launches += 1;
                Ok(false)
            },
        )
        .map_err(io::Error::other)?;
        assert_eq!(launches, 1);
        assert_eq!(
            load(&dir.path().join("schedule"))?.attempted,
            Some(now.date_naive())
        );
        Ok(())
    }

    #[test]
    fn installed_schedule_waits_for_exit_intake_and_shares_cancellation_with_manual_check(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("worker.exe");
        let marker = dir.path().join("update-installed");
        fs::write(&marker, b"")?;
        let installed = installed_at(&marker).map_err(io::Error::other)?.unwrap();
        let tomorrow = installed.date_naive().succ_opt().unwrap();
        let due = point(&Utc, tomorrow).unwrap();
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
                    assert!(launches <= 2, "只能补派发一次既有槽位");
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
        assert_eq!(
            load(&dir.path().join("schedule"))?.attempted,
            Some(tomorrow)
        );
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
        let installed = installed_at(&marker).map_err(io::Error::other)?.unwrap();
        let tomorrow = installed.date_naive().succ_opt().unwrap();
        let due = point(&Utc, tomorrow).unwrap();
        let directory = dir.path().to_path_buf();
        let (updates, events) = Updates::new().unwrap();
        let clock = updates.clock();
        let (entered, entry) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (observed, result) = mpsc::channel();
        let mut work = Some((entered, released, observed));

        updates.start_schedule(
            events,
            move || Ok(exe),
            move || Ok(directory),
            move || (due, Instant::now() + CATCH_UP),
            move |check| {
                let (entered, released, observed) = work.take().expect("槽位不能重复启动更新检查");
                let persisted = load(&dir.path().join("schedule")).map_err(|e| e.to_string())?;
                clock.send(ClockEvent::Stop).map_err(|e| e.to_string())?;
                check.launch(move |cancel| {
                    if entered.send(persisted).is_ok() && released.recv().is_ok() {
                        let _ = observed.send(cancel.load(Ordering::Acquire));
                    }
                })
            },
        );

        assert_eq!(
            entry.recv_timeout(Duration::from_secs(3)).unwrap(),
            Schedule {
                handled: Some(tomorrow),
                attempted: Some(tomorrow),
            }
        );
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
                    3 => Ok(Plan::Wait(Duration::from_hours(24))),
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
    fn local_check_skips_nonexistent_times_and_uses_first_overlapping_instant() -> io::Result<()> {
        let date = time(17, 0, 0)?.date_naive();
        let earliest = FixedOffset::east_opt(3_600).unwrap();
        let latest = FixedOffset::east_opt(0).unwrap();
        let first_available = date.and_hms_opt(17, 30, 0).unwrap();
        assert_eq!(
            point_with(date, |local| {
                if *local < first_available {
                    LocalResult::None
                } else {
                    LocalResult::Ambiguous(
                        earliest.from_local_datetime(local).single().unwrap(),
                        latest.from_local_datetime(local).single().unwrap(),
                    )
                }
            }),
            earliest.from_local_datetime(&first_available).single()
        );
        assert_eq!(point_with::<Utc>(date, |_| LocalResult::None), None);
        Ok(())
    }

    #[test]
    fn refusing_atomic_replacement_keeps_previous_schedule_and_allows_retry() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("schedule");
        let old = time(17, 0, 0)?.date_naive();
        let next = time(18, 0, 0)?.date_naive();
        save(&path, old, Some(old))?;
        let in_use = OpenOptions::new().read(true).share_mode(0).open(&path)?;
        assert!(save(&path, next, Some(next)).is_err());
        drop(in_use);
        assert_eq!(load(&path)?.attempted, Some(old));
        save(&path, next, Some(next))?;
        assert_eq!(load(&path)?.attempted, Some(next));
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
            || panic!("找不到程序时不能领取槽位"),
            || panic!("找不到程序时不能检查更新"),
        );
        assert_eq!(invalid_location, Err("找不到服务路径".into()));

        let read_only_directory = schedule_installation::<Utc>(
            Ok(exe),
            || Err("无法初始化更新目录".into()),
            &events,
            Instant::now(),
            || panic!("目录不可用时不能领取槽位"),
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
        let due = time(17, 17, 15)?;
        assert!(claim(dir.path(), &mut Wake::default(), due, || (
            due,
            Instant::now()
        ))
        .is_err());
        assert_eq!(fs::read(path)?, b"[");
        Ok(())
    }
}
