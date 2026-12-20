use super::*;

#[cfg(any(windows, test))]
pub(super) struct InstallAttempt<'a> {
    dir: &'a Path,
    #[cfg(windows)]
    package: &'a Path,
    id: &'a str,
    #[cfg(windows)]
    version: &'a str,
}

#[cfg(any(windows, test))]
pub(super) enum InstallFailure {
    NotStarted(String),
    Unknown(String),
}

#[cfg(any(windows, test))]
impl From<String> for InstallFailure {
    fn from(reason: String) -> Self { Self::NotStarted(reason) }
}

#[cfg(any(windows, test))]
impl InstallAttempt<'_> {
    pub(super) fn record_launch_intent(&self) -> Result<(), String> {
        store(self.dir, "installer.attempt", self.id.as_bytes())
    }
}

#[cfg(any(windows, test))]
pub(super) fn handoff<T>(
    dir: &Path, version: &str, operation_id: &str,
    execute: impl FnOnce(InstallAttempt<'_>) -> Result<T, InstallFailure>,
) -> Result<T, String> {
    #[cfg(windows)]
    let _pins = dir.ancestors().take(3).map(pin).collect::<Result<Vec<_>, _>>()
        .inspect_err(|reason| log_update_failure("install", "pin_cache", reason))?;
    let _guard = lock(dir).and_then(|guard| guard.ok_or_else(|| "更新操作进行中，请稍后重试".into()))
        .inspect_err(|reason| log_update_failure("install", "acquire_install_lock", reason))?;
    if installing(dir) {
        tracing::warn!(event = "update_install_refused", result = "previous_attempt_unresolved");
        return Err("上次安装仍在进行或结果尚未确认；请完成原安装程序，勿重复安装".into());
    }
    let (_package, _verified_file) = transfer::verified(dir, version)
        .inspect_err(|reason| log_update_failure("install", "verify_installer", reason))?;
    record(dir, &Status::Installing).inspect_err(|reason| log_update_failure("install", "persist_installing", reason))?;
    match execute(InstallAttempt {
        dir,
        #[cfg(windows)]
        package: &_package,
        id: operation_id,
        #[cfg(windows)]
        version,
    }) {
        Ok(value) => Ok(value),
        Err(InstallFailure::NotStarted(reason)) => {
            // Retain the reason and the verified package. Do not clear a previous attempt's receipt.
            if active_id(dir).as_deref() == Some(operation_id) {
                store(dir, &format!("installer-{operation_id}.outcome"), b"not_started")?;
            }
            record(dir, &Status::Ready(version.to_owned()))?;
            log_update_failure("install", "not_started", &reason);
            Err(reason)
        }
        Err(InstallFailure::Unknown(reason)) => {
            log_update_failure("install", "ownership_unknown", &reason);
            Err(reason)
        }
    }
}

#[cfg(any(windows, test))]
fn active_id(dir: &Path) -> Option<String> {
    read_attempt_id(dir).ok().flatten()
}

fn read_attempt_id(dir: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(dir.join("installer.attempt")) {
        Ok(attempt) => Uuid::parse_str(attempt.trim()).map(|id| Some(id.simple().to_string()))
            .map_err(|_| "上次安装的交接标识无法核实".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

/// An unrecognized or absent terminal receipt never grants permission to start another attempt.
pub(super) fn unresolved(dir: &Path) -> bool {
    let id = match read_attempt_id(dir) {
        Ok(Some(id)) => id,
        Ok(None) => return false,
        Err(_) => return true,
    };
    observe_install_receipt(dir);
    let lease = dir.join(format!("handoff-{id}"));
    terminal_receipt(dir, &id, "outcome").is_none() || accepted_but_unreleased(&lease)
}

fn accepted_but_unreleased(lease: &Path) -> bool {
    match fs::read_to_string(lease.join("accepted")) {
        Ok(accepted) => {
            let accepted = receipt_pid(&accepted);
            accepted.is_none() || fs::read_to_string(lease.join("released")).ok()
                .and_then(|receipt| receipt_pid(&receipt)) != accepted
        }
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

fn receipt_pid(receipt: &str) -> Option<u32> {
    receipt.trim_end_matches(['\r', '\n']).parse().ok().filter(|pid| *pid != 0)
}

#[cfg(windows)]
fn prior_rejection(ctx: &InstallAttempt<'_>, lease: &Path) -> Result<Option<String>, String> {
    use jchtools_foundation::app_exit::maintenance;
    if let Some(reason) = maintenance::rejection(lease)? {
        return Ok(Some(reason));
    }
    // A terminal receipt before handoff can also account for an explicit policy refusal.
    let result = terminal_receipt(ctx.dir, ctx.id, "result")
        .or_else(|| terminal_receipt(ctx.dir, ctx.id, "outcome"));
    Ok(match result {
        Some(result @ ("not_started" | "policy_rejected" | "install_root_mismatch"
            | "install_directory_denied" | "maintenance_failed")) =>
                Some(format!("安装器拒绝交接（{result}）")),
        _ => None,
    })
}

#[cfg(windows)]
trait NativeAttempt {
    fn path(&self) -> &Path;
    fn stop_idle(&self) -> Result<(), String>;
    fn authorize_recovery(self) -> Result<Option<(PathBuf, bool)>, String>;
}

#[cfg(windows)]
impl NativeAttempt for jchtools_foundation::app_exit::maintenance::Attempt {
    fn path(&self) -> &Path { jchtools_foundation::app_exit::maintenance::Attempt::path(self) }

    fn stop_idle(&self) -> Result<(), String> {
        jchtools_foundation::app_exit::maintenance::Attempt::stop_idle(
            self,
            jchtools_xberg::xberg_runtime::stop_idle_for_maintenance,
        )
    }

    fn authorize_recovery(self) -> Result<Option<(PathBuf, bool)>, String> {
        jchtools_foundation::app_exit::maintenance::Attempt::authorize_recovery(self)
    }
}

#[cfg(windows)]
struct NativeHooks<A, I> {
    background_allowed: fn() -> Result<(), String>,
    for_update: Box<dyn FnOnce(&Path, &str, &str, &Path, bool) -> Result<A, String>>,
    spawn: Box<dyn FnOnce(&Path, &[std::ffi::OsString]) -> io::Result<I>>,
    installer_id: fn(&I) -> u32,
    installer_exited: fn(&mut I) -> Result<bool, String>,
    verified_acceptance: fn(&Path, u32) -> Result<Option<u32>, String>,
    rejection: fn(&InstallAttempt<'_>, &Path) -> Result<Option<String>, String>,
    now: fn() -> std::time::Instant,
    wait: fn(std::time::Duration),
}

#[cfg(windows)]
pub struct AcceptedUpdate<A = jchtools_foundation::app_exit::maintenance::Attempt> {
    attempt: A,
    pause: jchtools_foundation::app_exit::maintenance::IntakePause,
}

#[cfg(windows)]
impl AcceptedUpdate<jchtools_foundation::app_exit::maintenance::Attempt> {
    pub fn leave(self) { self.pause.commit(); }

    pub fn decline(self) -> Result<(), String> { self.attempt.decline() }
}

#[cfg(windows)]
fn install_in(
    dir: &Path,
    version: &str,
    operation_id: &str,
    prepare_window: impl FnMut() -> Result<(), String>,
    recover: impl FnOnce(&Path, bool) -> Result<(), String>,
) -> Result<AcceptedUpdate, String> {
    let _entered = jchtools_foundation::logging::operation_span_with_id("app_update", "install", operation_id).entered();
    tracing::info!(event = "update_install_requested", version);
    handoff(dir, version, operation_id, |ctx| {
        native::<jchtools_foundation::app_exit::maintenance::Attempt, std::process::Child>(
            ctx,
            prepare_window,
            recover,
            NativeHooks {
                background_allowed: jchtools_xberg::xberg_runtime::background_allowed,
                for_update: Box::new(jchtools_foundation::app_exit::maintenance::Attempt::for_update),
                spawn: Box::new(|package, args| std::process::Command::new(package).args(args).spawn()),
                installer_id: std::process::Child::id,
                installer_exited: |installer| installer.try_wait().map(|status| status.is_some()).map_err(io_error),
                verified_acceptance: jchtools_foundation::app_exit::maintenance::verified_acceptance,
                rejection: prior_rejection,
                now: std::time::Instant::now,
                wait: std::thread::sleep,
            },
        )
    })
}

#[cfg(windows)]
pub fn install(
    version: &str,
    prepare_window: impl FnMut() -> Result<(), String>,
    recover: impl FnOnce(&Path, bool) -> Result<(), String>,
) -> Result<AcceptedUpdate, String> {
    let operation_id = Uuid::new_v4().simple().to_string();
    let dir = directory().inspect_err(|reason| log_update_failure("install", "cache_directory", reason))?;
    install_in(&dir, version, &operation_id, prepare_window, recover)
}

#[cfg(windows)]
fn native<A, I>(
    ctx: InstallAttempt<'_>, mut window: impl FnMut() -> Result<(), String>,
    recover: impl FnOnce(&Path, bool) -> Result<(), String>,
    hooks: NativeHooks<A, I>,
) -> Result<AcceptedUpdate<A>, InstallFailure>
where
    A: NativeAttempt,
{
    use jchtools_foundation::app_exit::maintenance::{self, IntakePause};
    let NativeHooks {
        background_allowed,
        for_update,
        spawn,
        installer_id,
        installer_exited,
        verified_acceptance,
        rejection,
        now,
        wait,
    } = hooks;
    let pause = IntakePause::acquire()?;
    window()?;
    let lease = ctx.dir.join(format!("handoff-{}", ctx.id));
    fs::create_dir(&lease).map_err(io_error)
        .inspect_err(|reason| log_update_failure("install", "create_handoff_directory", reason))?;
    let allowed = background_allowed().is_ok();
    let mut lease_argument = std::ffi::OsString::from("/JchUpdateLease=");
    lease_argument.push(lease.as_os_str());
    let attempt = match for_update(&lease, ctx.id, ctx.version, ctx.package, allowed) {
        Ok(attempt) => attempt,
        Err(reason) => {
            // A concurrent tray decision never leaves an empty per-attempt directory behind.
            let _ = fs::remove_dir(lease);
            log_update_failure("install", "acquire_maintenance_gate", &reason);
            return Err(InstallFailure::NotStarted(reason));
        }
    };
    let result = (|| {
        attempt.stop_idle()?;
        window()?;
        ctx.record_launch_intent()?;
        tracing::info!(event = "update_installer_spawn_requested", installer = %ctx.package.display(),
            parent_pid = std::process::id(), acceptance_timeout_ms = 50_000);
        let args = [
            std::ffi::OsString::from("/JchUpdate"),
            std::ffi::OsString::from(format!("/JchUpdateDiagnostic={}", ctx.id)),
            std::ffi::OsString::from(format!("/JchUpdateParent={}", std::process::id())),
            lease_argument,
        ];
        let mut installer = spawn(ctx.package, &args).map_err(|error| {
            tracing::error!(event = "update_installer_spawn_failed", error_kind = ?error.kind(), error_code = error.raw_os_error());
            format!("无法启动安装程序：{error}")
        })?;
        let pid = installer_id(&installer);
        maintenance::record_launcher(attempt.path(), pid).map_err(InstallFailure::Unknown)?;
        tracing::info!(event = "update_installer_waiting_for_acceptance", launcher_pid = pid);
        wait_for_acceptance(
            now() + std::time::Duration::from_secs(50),
            || verified_acceptance(attempt.path(), pid),
            || rejection(&ctx, attempt.path()),
            || installer_exited(&mut installer),
            now,
            wait,
        )
    })();
    match result {
        Ok(()) => Ok(AcceptedUpdate { attempt, pause }),
        Err(InstallFailure::NotStarted(mut reason)) => {
            drop(pause);
            let restored = attempt.authorize_recovery().and_then(|plan| {
                if let Some((path, autostart)) = plan {
                    tracing::info!(event = "update_background_recovery_requested", autostart);
                    recover(&path, autostart)?;
                    tracing::info!(event = "update_background_recovery_confirmed");
                }
                Ok(())
            });
            if let Err(error) = restored {
                reason = format!("{reason}。后台恢复未完成：{error}；可重新打开秒启工具箱");
                tracing::warn!(event = "update_recovery_failed", reason = %jchtools_foundation::logging::safe_error(&error));
            }
            Err(InstallFailure::NotStarted(reason))
        }
        Err(unknown) => Err(unknown),
    }
}

#[cfg(any(windows, test))]
fn wait_for_acceptance(
    deadline: std::time::Instant,
    accept: impl Fn() -> Result<Option<u32>, String>,
    reject: impl Fn() -> Result<Option<String>, String>,
    mut launcher_exited: impl FnMut() -> Result<bool, String>,
    now: impl Fn() -> std::time::Instant,
    wait: impl Fn(std::time::Duration),
) -> Result<(), InstallFailure> {
    loop {
        if let Some(pid) = accept().map_err(InstallFailure::Unknown)? {
            tracing::info!(event = "update_installer_acceptance_confirmed", installer_pid = pid);
            return Ok(());
        }
        if let Some(reason) = reject().map_err(InstallFailure::Unknown)? {
            if launcher_exited().map_err(InstallFailure::Unknown)? {
                // Recheck after the original process completed before authorizing recovery.
                if accept().map_err(InstallFailure::Unknown)?.is_some() { return Ok(()); }
                return Err(InstallFailure::NotStarted(reason));
            }
        }
        if now() >= deadline {
            return Err(InstallFailure::Unknown("尚未确认安装器是否接管。请完成或关闭原安装程序并检查结果，勿重复安装。".into()));
        }
        wait(std::time::Duration::from_millis(100));
    }
}

#[cfg(not(windows))]
pub fn install(
    _: &str,
    _: impl FnMut() -> Result<(), String>,
    _: impl FnOnce(&Path, bool) -> Result<(), String>,
) -> Result<(), String> {
    Err("当前平台不支持自动安装".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, time::{Duration, Instant}};

    #[test]
    fn an_exited_launcher_without_receipt_cannot_authorize_recovery() {
        let start = Instant::now();
        let clock = Cell::new(start);
        let outcome = wait_for_acceptance(start + Duration::from_millis(200), || Ok(None), || Ok(None),
            || Ok(true), || clock.get(), |sleep| clock.set(clock.get() + sleep));
        assert!(matches!(outcome, Err(InstallFailure::Unknown(_))));
    }

    #[test]
    fn missing_response_before_deadline_does_not_repeat_a_spawn() {
        let started = Instant::now();
        let acceptance_reads = Cell::new(0);
        let paused = Cell::new(Duration::ZERO);
        let result = wait_for_acceptance(started + Duration::from_millis(500), || {
            acceptance_reads.set(acceptance_reads.get() + 1);
            Ok((paused.get() >= Duration::from_millis(200)).then_some(42))
        }, || Ok(None), || panic!("未拒绝就不能以启动器退出推断结果"),
            || started + paused.get(), |elapsed| paused.set(paused.get() + elapsed));
        assert!(result.is_ok());
        assert_eq!(acceptance_reads.get(), 3);
    }

    #[test]
    fn a_late_acceptance_beats_the_initial_rejection() {
        let start = Instant::now();
        let calls = Cell::new(0);
        let outcome = wait_for_acceptance(start, || {
            calls.set(calls.get() + 1);
            Ok((calls.get() == 2).then_some(12))
        }, || Ok(Some("拒绝".into())), || Ok(true), || start, |_| panic!("不得重试"));
        assert!(outcome.is_ok());
    }

    #[test]
    fn an_explicit_rejection_is_recoverable_only_after_original_launcher_exit() {
        let start = Instant::now();
        let stopped = Cell::new(false);
        let outcome = wait_for_acceptance(start + Duration::from_secs(1), || Ok(None), || Ok(Some("忙".into())),
            || Ok(stopped.get()), || start, |_| stopped.set(true));
        assert!(matches!(outcome, Err(InstallFailure::NotStarted(reason)) if reason == "忙"));
    }

    /// 替身探针确认交接后，诊断事件可还原被确认的安装器进程号。
    #[test]
    fn wait_for_acceptance_logs_confirmed_installer_pid_from_fake_probe() {
        let start = Instant::now();
        let (outcome, events) = super::super::tests::capture_events(|| {
            wait_for_acceptance(
                start + Duration::from_secs(1),
                || Ok(Some(4242)),
                || Ok(None),
                || panic!("确认后不应查询启动器退出"),
                || start,
                |_| panic!("确认后不应等待"),
            )
        });
        assert!(outcome.is_ok());
        assert!(
            events.iter().any(|event| event.contains("event=update_installer_acceptance_confirmed")
                && event.contains("installer_pid=4242")),
            "诊断事件必须还原交接确认结果：{events:?}"
        );
    }

    #[test]
    fn successful_handoff_returns_value_and_keeps_installing_state() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        transfer::cache_fixture(dir, version, b"verified installer");
        let id = Uuid::new_v4().simple().to_string();
        let value = handoff(dir, version, &id, |attempt| -> Result<u32, InstallFailure> {
            attempt.record_launch_intent()?;
            Ok(7)
        })?;
        assert_eq!(value, 7);
        assert_eq!(fs::read_to_string(dir.join("installer.attempt")).map_err(io_error)?, id);
        assert_eq!(shared_status(dir), Status::Installing);
        let converted: InstallFailure = "启动失败".to_string().into();
        assert!(matches!(converted, InstallFailure::NotStarted(reason) if reason == "启动失败"));
        Ok(())
    }

    /// 拒绝凭据优先于终态回执；终态只识别明确的拒绝枚举。
    #[cfg(windows)]
    #[test]
    fn prior_rejection_reads_lease_receipt_and_explicit_terminal_outcomes() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path().join("updates/cache");
        fs::create_dir_all(&dir).map_err(io_error)?;
        let id = Uuid::new_v4().simple().to_string();
        let lease = dir.join(format!("handoff-{id}"));
        fs::create_dir(&lease).map_err(io_error)?;
        let package = dir.join("installer.exe");
        let ctx = || InstallAttempt { dir: &dir, package: &package, id: &id, version: "99.0.0" };

        fs::write(lease.join("rejected"), "窗口正忙").map_err(io_error)?;
        assert_eq!(prior_rejection(&ctx(), &lease)?, Some("窗口正忙".into()));
        fs::remove_file(lease.join("rejected")).map_err(io_error)?;
        assert_eq!(prior_rejection(&ctx(), &lease)?, None);

        let receipt = dir.join(format!("installer-{id}.result"));
        for result in [
            "not_started",
            "policy_rejected",
            "install_root_mismatch",
            "install_directory_denied",
            "maintenance_failed",
        ] {
            fs::write(&receipt, result).map_err(io_error)?;
            assert_eq!(
                prior_rejection(&ctx(), &lease)?,
                Some(format!("安装器拒绝交接（{result}）")),
                "{result}"
            );
        }
        for result in ["completed", "half-written"] {
            fs::write(&receipt, result).map_err(io_error)?;
            assert_eq!(prior_rejection(&ctx(), &lease)?, None, "{result}");
        }
        fs::remove_file(&receipt).map_err(io_error)?;

        let outcome = dir.join(format!("installer-{id}.outcome"));
        fs::write(&outcome, "maintenance_failed").map_err(io_error)?;
        assert_eq!(
            prior_rejection(&ctx(), &lease)?,
            Some("安装器拒绝交接（maintenance_failed）".into())
        );
        fs::remove_file(&outcome).map_err(io_error)?;

        fs::create_dir(lease.join("rejected")).map_err(io_error)?;
        assert!(prior_rejection(&ctx(), &lease).is_err(), "不安全的拒绝凭据必须报错");
        Ok(())
    }

    #[cfg(windows)]
    struct FakeAttempt {
        dir: PathBuf,
        stop: Result<(), String>,
        recovery: Result<Option<(PathBuf, bool)>, String>,
    }

    #[cfg(windows)]
    impl NativeAttempt for FakeAttempt {
        fn path(&self) -> &Path { &self.dir }
        fn stop_idle(&self) -> Result<(), String> { self.stop.clone() }
        fn authorize_recovery(self) -> Result<Option<(PathBuf, bool)>, String> { self.recovery }
    }

    #[cfg(windows)]
    fn panic_exit(_: &mut u32) -> Result<bool, String> { panic!("不应查询启动器退出") }

    #[cfg(windows)]
    fn panic_accept(_: &Path, _: u32) -> Result<Option<u32>, String> { panic!("不应确认交接") }

    #[cfg(windows)]
    fn panic_reject(_: &InstallAttempt<'_>, _: &Path) -> Result<Option<String>, String> {
        panic!("不应读取拒绝凭据")
    }

    #[cfg(windows)]
    fn exited_after_launch(_: &mut u32) -> Result<bool, String> { Ok(true) }

    #[cfg(windows)]
    fn not_accepted(_: &Path, _: u32) -> Result<Option<u32>, String> { Ok(None) }

    #[cfg(windows)]
    fn rejected_busy(_: &InstallAttempt<'_>, _: &Path) -> Result<Option<String>, String> {
        Ok(Some("主窗口正忙".into()))
    }

    #[cfg(windows)]
    fn accepted_pid(_: &Path, pid: u32) -> Result<Option<u32>, String> { Ok(Some(pid)) }

    #[cfg(windows)]
    fn probe_failure(_: &Path, _: u32) -> Result<Option<u32>, String> {
        Err("探针不可用".into())
    }

    #[cfg(windows)]
    fn allow_background() -> Result<(), String> { Ok(()) }

    #[cfg(windows)]
    fn fake_installer_id(pid: &u32) -> u32 { *pid }

    #[cfg(windows)]
    fn never_wait(_: std::time::Duration) { panic!("替身流程不得真实等待") }

    #[cfg(windows)]
    fn fake_hooks(
        attempt: Result<FakeAttempt, String>,
        spawn: io::Result<u32>,
        installer_exited: fn(&mut u32) -> Result<bool, String>,
        verified_acceptance: fn(&Path, u32) -> Result<Option<u32>, String>,
        rejection: fn(&InstallAttempt<'_>, &Path) -> Result<Option<String>, String>,
    ) -> NativeHooks<FakeAttempt, u32> {
        NativeHooks {
            background_allowed: allow_background,
            for_update: Box::new(move |_, _, _, _, _| attempt),
            spawn: Box::new(move |_, _| spawn),
            installer_id: fake_installer_id,
            installer_exited,
            verified_acceptance,
            rejection,
            now: std::time::Instant::now,
            wait: never_wait,
        }
    }

    #[cfg(windows)]
    fn fake_attempt(dir: &Path) -> FakeAttempt {
        FakeAttempt { dir: dir.to_path_buf(), stop: Ok(()), recovery: Ok(None) }
    }

    #[cfg(windows)]
    #[test]
    fn native_refuses_occupied_lease_path_and_releases_pause() -> Result<(), String> {
        let _serial = super::super::tests::native_lock();
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let package = dir.join("installer-99.0.0.exe");
        let id = Uuid::new_v4().simple().to_string();
        let lease = dir.join(format!("handoff-{id}"));
        fs::write(&lease, b"unrelated").map_err(io_error)?;
        let ctx = InstallAttempt { dir, package: &package, id: &id, version: "99.0.0" };
        let outcome = native(
            ctx,
            || Ok(()),
            |_, _| panic!("未创建交接目录不得恢复"),
            fake_hooks(Ok(fake_attempt(dir)), Ok(1), panic_exit, panic_accept, panic_reject),
        );
        assert!(
            matches!(&outcome, Err(InstallFailure::NotStarted(reason)) if reason.contains("无法访问更新缓存")),
            "交接目录被占用必须作为未开始交回"
        );
        assert_eq!(fs::read(&lease).map_err(io_error)?, b"unrelated");
        let _pause = jchtools_foundation::app_exit::maintenance::IntakePause::acquire()
            .map_err(|reason| format!("失败路径未释放接单暂停：{reason}"))?;
        Ok(())
    }

    /// 维护门拒绝时回滚本次新建的交接目录，且不调用后台恢复。
    #[cfg(windows)]
    #[test]
    fn native_rolls_back_lease_when_maintenance_gate_refuses() -> Result<(), String> {
        let _serial = super::super::tests::native_lock();
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path().join("updates/cache");
        fs::create_dir_all(&dir).map_err(io_error)?;
        let package = dir.join("installer-99.0.0.exe");
        let id = Uuid::new_v4().simple().to_string();
        let lease = dir.join(format!("handoff-{id}"));
        let ctx = InstallAttempt { dir: &dir, package: &package, id: &id, version: "99.0.0" };
        let outcome = native(
            ctx,
            || Ok(()),
            |_, _| panic!("维护门未接受交接不得调用后台恢复"),
            fake_hooks(
                Err("维护门正忙".into()),
                Ok(1),
                panic_exit,
                panic_accept,
                panic_reject,
            ),
        );
        assert!(
            matches!(&outcome, Err(InstallFailure::NotStarted(reason)) if reason == "维护门正忙"),
            "维护门拒绝必须作为未开始交回"
        );
        assert!(!lease.exists(), "被拒绝的交接必须删除本次空目录");
        let _pause = jchtools_foundation::app_exit::maintenance::IntakePause::acquire()
            .map_err(|reason| format!("失败路径未释放接单暂停：{reason}"))?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn native_spawn_failure_returns_not_started_without_recovery() -> Result<(), String> {
        let _serial = super::super::tests::native_lock();
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let package = dir.join("installer-99.0.0.exe");
        let id = Uuid::new_v4().simple().to_string();
        let ctx = InstallAttempt { dir, package: &package, id: &id, version: "99.0.0" };
        let outcome = native(
            ctx,
            || Ok(()),
            |_, _| panic!("未授权恢复不得调用恢复"),
            fake_hooks(
                Ok(fake_attempt(dir)),
                Err(io::Error::other("安装器被隔离")),
                panic_exit,
                panic_accept,
                panic_reject,
            ),
        );
        assert!(
            matches!(&outcome, Err(InstallFailure::NotStarted(reason))
                if reason.contains("无法启动安装程序") && reason.contains("安装器被隔离")),
            "启动失败必须保留原因并作为未开始交回"
        );
        assert!(dir.join("installer.attempt").is_file());
        let _pause = jchtools_foundation::app_exit::maintenance::IntakePause::acquire()
            .map_err(|reason| format!("失败路径未释放接单暂停：{reason}"))?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn native_reports_rejection_and_confirms_recovery_plan() -> Result<(), String> {
        let _serial = super::super::tests::native_lock();
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let package = dir.join("installer-99.0.0.exe");
        let id = Uuid::new_v4().simple().to_string();
        let plan_path = dir.join("stopped-host.json");
        let recovered = Cell::new(false);
        let attempt = FakeAttempt {
            dir: dir.to_path_buf(),
            stop: Ok(()),
            recovery: Ok(Some((plan_path.clone(), true))),
        };
        let ctx = InstallAttempt { dir, package: &package, id: &id, version: "99.0.0" };
        let outcome = native(
            ctx,
            || Ok(()),
            |path, autostart| {
                assert_eq!(path, plan_path.as_path());
                assert!(autostart);
                recovered.set(true);
                Ok(())
            },
            fake_hooks(Ok(attempt), Ok(555), exited_after_launch, not_accepted, rejected_busy),
        );
        assert!(recovered.get(), "授权恢复计划必须交给调用方");
        assert!(
            matches!(&outcome, Err(InstallFailure::NotStarted(reason)) if reason == "主窗口正忙"),
            "明确拒绝应作为未开始交回"
        );
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json")).map_err(io_error)?,
            "555"
        );
        let _pause = jchtools_foundation::app_exit::maintenance::IntakePause::acquire()
            .map_err(|reason| format!("失败路径未释放接单暂停：{reason}"))?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn native_appends_recovery_failure_to_rejection_reason() -> Result<(), String> {
        let _serial = super::super::tests::native_lock();
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let package = dir.join("installer-99.0.0.exe");
        let id = Uuid::new_v4().simple().to_string();
        let attempt = FakeAttempt {
            dir: dir.to_path_buf(),
            stop: Ok(()),
            recovery: Ok(Some((dir.join("stopped-host.json"), false))),
        };
        let ctx = InstallAttempt { dir, package: &package, id: &id, version: "99.0.0" };
        let outcome = native(
            ctx,
            || Ok(()),
            |_, _| Err("后台恢复失败".into()),
            fake_hooks(Ok(attempt), Ok(556), exited_after_launch, not_accepted, rejected_busy),
        );
        let reason = match &outcome {
            Err(InstallFailure::NotStarted(reason)) => reason,
            _ => panic!("恢复失败不得确认安装交接"),
        };
        assert!(reason.contains("主窗口正忙"), "{reason}");
        assert!(reason.contains("后台恢复未完成：后台恢复失败"), "{reason}");
        assert!(reason.contains("可重新打开秒启工具箱"), "{reason}");
        let _pause = jchtools_foundation::app_exit::maintenance::IntakePause::acquire()
            .map_err(|reason| format!("失败路径未释放接单暂停：{reason}"))?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn native_preserves_unknown_probe_failure_without_recovery() -> Result<(), String> {
        let _serial = super::super::tests::native_lock();
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let package = dir.join("installer-99.0.0.exe");
        let id = Uuid::new_v4().simple().to_string();
        let attempt = FakeAttempt {
            dir: dir.to_path_buf(),
            stop: Ok(()),
            recovery: Ok(Some((dir.join("never-recover.json"), true))),
        };
        let ctx = InstallAttempt { dir, package: &package, id: &id, version: "99.0.0" };
        let outcome = native(
            ctx,
            || Ok(()),
            |_, _| panic!("所有权未知时不得调用恢复"),
            fake_hooks(Ok(attempt), Ok(777), panic_exit, probe_failure, panic_reject),
        );
        assert!(
            matches!(&outcome, Err(InstallFailure::Unknown(reason)) if reason == "探针不可用"),
            "探针失败必须保留未知状态"
        );
        let _pause = jchtools_foundation::app_exit::maintenance::IntakePause::acquire()
            .map_err(|reason| format!("失败路径未释放接单暂停：{reason}"))?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn native_returns_accepted_update_and_records_launcher_pid() -> Result<(), String> {
        let _serial = super::super::tests::native_lock();
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let package = dir.join("installer-99.0.0.exe");
        let id = Uuid::new_v4().simple().to_string();
        let ctx = InstallAttempt { dir, package: &package, id: &id, version: "99.0.0" };
        let outcome = native(
            ctx,
            || Ok(()),
            |_, _| panic!("已确认交接不得调用恢复"),
            fake_hooks(Ok(fake_attempt(dir)), Ok(888), panic_exit, accepted_pid, panic_reject),
        );
        let accepted = match outcome {
            Ok(accepted) => accepted,
            Err(_) => panic!("已确认的安装交接必须返回凭据"),
        };
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json")).map_err(io_error)?,
            "888"
        );
        assert!(dir.join("installer.attempt").is_file());
        drop(accepted);
        let _pause = jchtools_foundation::app_exit::maintenance::IntakePause::acquire()
            .map_err(|reason| format!("成功路径释放凭据后接单暂停仍被占用：{reason}"))?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn install_in_window_failure_falls_back_to_ready_and_releases_pause() -> Result<(), String> {
        let _serial = super::super::tests::native_lock();
        let tmp = tempfile::tempdir().map_err(io_error)?;
        let dir = tmp.path();
        let version = "99.0.0";
        transfer::cache_fixture(dir, version, b"verified installer");
        let operation_id = Uuid::new_v4().simple().to_string();
        let outcome = install_in(dir, version, &operation_id, || Err("窗口尚未就绪".into()), |_, _| {
            panic!("窗口失败不得恢复")
        });
        let reason = match outcome {
            Ok(_) => panic!("窗口失败不得确认交接"),
            Err(reason) => reason,
        };
        assert!(reason.contains("窗口尚未就绪"), "{reason}");
        assert_eq!(observe(dir)?, Status::Ready(version.into()));
        assert!(!dir.join("installer.attempt").exists());
        let _pause = jchtools_foundation::app_exit::maintenance::IntakePause::acquire()
            .map_err(|reason| format!("失败路径未释放接单暂停：{reason}"))?;
        Ok(())
    }
}
