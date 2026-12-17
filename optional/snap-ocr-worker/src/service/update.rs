use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate, TimeDelta, TimeZone, Utc};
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
    fn launch(self: &Arc<Self>) -> Result<bool, String> {
        let mut state = self.state();
        if !state.accepting {
            return Ok(false);
        }
        if state.active {
            return Ok(true);
        }
        state.active = true;
        self.cancel.store(false, Ordering::Release);
        let check = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name("jchtools-update-check".into())
            .spawn(move || {
                jchtools_assets::app_update::automatic(&check.cancel);
                check.state().active = false;
            })
        {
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
        // 裸开发运行没有安装标记；测试构建连已安装目录内也不启动生产调度。
        if cfg!(any(test, feature = "test-hooks")) {
            return None;
        }
        let (clock, events) = mpsc::channel();
        let check = Arc::new(Check::default());
        check.state().accepting = true;
        Some((Self { check, clock }, events))
    }

    pub(super) fn clock(&self) -> mpsc::Sender<ClockEvent> {
        self.clock.clone()
    }

    pub(super) fn start(&self, events: mpsc::Receiver<ClockEvent>) {
        let check = Arc::clone(&self.check);
        let started = Instant::now();
        let result = std::thread::Builder::new()
            .name("jchtools-update-schedule".into())
            .spawn(move || {
                if let Err(error) = run_schedule(events, &check, started) {
                    tracing::warn!(event = "update_schedule_stopped", %error, "自动更新调度已停止");
                }
            });
        if let Err(error) = result {
            tracing::warn!(event = "update_schedule_spawn_failed", %error, "无法启动自动更新调度");
        }
    }

    pub(super) fn check_now(&self) -> Result<(), String> {
        if self.check.launch()? {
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
        let _ = self.clock.send(ClockEvent::Stop);
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_schedule(
    events: mpsc::Receiver<ClockEvent>,
    check: &Arc<Check>,
    started: Instant,
) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let marker = match fs::symlink_metadata(exe.with_file_name("update-installed")) {
        Ok(marker)
            if marker.is_file() && marker.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 =>
        {
            marker
        }
        Ok(_) => return Err("安装时间标记无效".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let installed = DateTime::<Utc>::from(marker.modified().map_err(|error| error.to_string())?);
    let dir = jchtools_assets::app_update::directory()?;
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
            claim(&dir, &mut wake, installed, || {
                (Local::now(), Instant::now())
            })
            .map_err(|error| error.to_string())?
        };
        match plan {
            Plan::Check => match check.launch() {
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
    let mut local = date.and_hms_opt(17, 15, 0)?;
    while local.date() == date {
        // 时间回拨导致的重叠只取首次；跳过的本地时间顺延至当日首个有效点。
        if let Some(time) = zone.from_local_datetime(&local).earliest() {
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
    fn failed_schedule_write_never_claims_network_attempt() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("schedule.new"))?;
        let installed = time(17, 16, 0)?;
        let due = time(17, 17, 15)?;
        assert!(claim(dir.path(), &mut Wake::default(), installed, || {
            (due, Instant::now())
        })
        .is_err());
        assert!(!dir.path().join("schedule").exists());
        Ok(())
    }
}
