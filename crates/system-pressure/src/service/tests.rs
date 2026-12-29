#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::window::{Disk, Sample};
use chrono::DateTime;
use std::cell::{Cell, RefCell};
use std::os::windows::{fs::OpenOptionsExt, process::ExitStatusExt};
use std::process::ExitStatus;
use std::sync::Mutex;
use tracing::{
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    Event, Metadata, Subscriber,
};

#[derive(Default)]
struct EventFields {
    event: String,
    reason: String,
}

impl Visit for EventFields {
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "event" => self.event = value.to_owned(),
            "reason" => self.reason = value.to_owned(),
            _ => {}
        }
    }
}

#[derive(Clone)]
struct Events(Arc<Mutex<Vec<EventFields>>>);

impl Subscriber for Events {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = EventFields::default();
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields);
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

fn events<T>(run: impl FnOnce() -> T) -> (T, Vec<EventFields>) {
    let records = Arc::new(Mutex::new(Vec::new()));
    let result = tracing::subscriber::with_default(Events(Arc::clone(&records)), run);
    let records = std::mem::take(&mut *records.lock().unwrap());
    (result, records)
}

fn fake_sample() -> Sample {
    Sample {
        at: DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        cpu: Some(1.0),
        memory: Some(2.0),
        disks: vec![Disk {
            number: 0,
            busy: Some(3.0),
            read: Some(4.0),
            write: Some(5.0),
        }],
    }
}

fn hold_service_lock(root: &Path) -> File {
    let file = lock_file(root, SERVICE_LOCK).unwrap();
    FileExt::try_lock_exclusive(&file).unwrap();
    file
}

struct ManualClock<F> {
    origin: Instant,
    elapsed: Cell<Duration>,
    on_sleep: F,
}

impl<F: Fn(Duration)> ManualClock<F> {
    fn new(on_sleep: F) -> Self {
        Self {
            origin: Instant::now(),
            elapsed: Cell::new(Duration::ZERO),
            on_sleep,
        }
    }

    fn advance(&self, duration: Duration) {
        let elapsed = self.elapsed.get() + duration;
        assert!(elapsed < Duration::from_secs(120), "业务循环未退出");
        self.elapsed.set(elapsed);
    }
}

impl<F: Fn(Duration)> Clock for ManualClock<F> {
    fn now(&self) -> Instant {
        self.origin + self.elapsed.get()
    }

    fn sleep(&self, duration: Duration) {
        self.advance(duration);
        (self.on_sleep)(self.elapsed.get());
    }
}

fn clock() -> ManualClock<fn(Duration)> {
    ManualClock::new(|_| {})
}

#[test]
fn prepares_only_the_selected_state_directory_and_reports_creation_failure() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("state").join("pressure");
    assert_eq!(root(|| Ok(dir.clone())).unwrap(), dir);
    assert!(dir.is_dir());
    assert!(!dir.join(READY).exists());

    let file = temp.path().join("file");
    std::fs::write(&file, "已有数据").unwrap();
    let error = root(|| Ok(file.join("state"))).unwrap_err();
    assert!(error.contains("无法创建系统压力状态目录"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "已有数据");
    assert_eq!(root(|| Err("无法定位数据目录".into())).unwrap_err(), "无法定位数据目录");
}

#[test]
fn file_state_helpers_cover_present_missing_and_errors() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let target = root.join("state.txt");
    assert_eq!(read_if_present(&target).unwrap(), None);
    remove_if_present(&target).unwrap();
    std::fs::write(&target, "hello").unwrap();
    assert_eq!(read_if_present(&target).unwrap().as_deref(), Some("hello"));
    assert!(read_if_present(root).is_err(), "目录不可按文本读取");
    assert!(remove_if_present(root).is_err(), "目录不可按文件删除");
    remove_if_present(&target).unwrap();

    publish(root, READY, "42").unwrap();
    assert_eq!(
        read_if_present(&root.join(READY)).unwrap().as_deref(),
        Some("42")
    );
    assert!(!root.join("system-pressure.ready.pending").exists());

    let file_root = root.join("a-file");
    std::fs::write(&file_root, b"x").unwrap();
    assert!(publish(&file_root, READY, "1").is_err());
    assert!(lock_file(&file_root, SERVICE_LOCK).is_err());

    let contended_error =
        std::io::Error::from_raw_os_error(fs2::lock_contended_error().raw_os_error().unwrap());
    assert!(contended(&contended_error));
    assert!(!contended(&std::io::Error::from_raw_os_error(5)));
}
 
#[test]
fn control_lock_waits_for_existing_operation_or_times_out_without_modifying_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let held = RefCell::new(Some(control_lock(root, &clock()).unwrap()));
    let ticking = ManualClock::new(|elapsed| {
        if elapsed == POLL * 2 {
            drop(held.borrow_mut().take());
        }
    });
    let lock = control_lock(root, &ticking).unwrap();
    assert_eq!(ticking.elapsed.get(), POLL * 2);
    let blocked = clock();
    let error = control_lock(root, &blocked).unwrap_err();
    assert_eq!(blocked.elapsed.get(), Duration::from_secs(30));
    assert!(error.contains("无法取得系统压力启停锁"));
    assert!(!root.join(STOP).exists());
    drop(lock);
}

#[test]
fn preview_is_only_used_before_the_first_recording() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let initial = status_at(root, || root.join("preview.csv")).unwrap();
    assert_eq!(initial.output_path.as_deref(), root.join("preview.csv").to_str());

    let held = hold_service_lock(root);
    publish(root, READY, "123").unwrap();
    let live = status_at(root, || panic!("运行中不能用预览路径代替实际路径")).unwrap();
    assert!(live.running);
    assert_eq!(live.output_path, None);

    publish(root, OUTPUT, "actual.csv").unwrap();
    drop(held);
    let stopped = status_at(root, || panic!("停止后保留实际文件位置")).unwrap();
    assert!(!stopped.running);
    assert_eq!(stopped.output_path.as_deref(), Some("actual.csv"));
}

#[test]
fn observation_does_not_require_exclusive_access_or_create_a_service_lock() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    publish(root, READY, "旧就绪").unwrap();
    assert!(!snapshot(root).unwrap().running);
    assert!(!root.join(SERVICE_LOCK).exists());

    let reader = lock_file(root, SERVICE_LOCK).unwrap();
    FileExt::try_lock_shared(&reader).unwrap();
    assert!(
        !snapshot(root).unwrap().running,
        "共享读取不代表后台持有独占锁"
    );
}

#[test]
fn hosted_start_reports_listener_failure_without_waiting_for_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let clock = clock();
    let failure = "正在退出，无法登记系统压力记录";
    let result = start_at(
        root,
        None,
        &clock,
        || false,
        || {
            let error = serve_at::<()>(
                root,
                &root.join("pressure.csv"),
                |_| Err(failure.into()),
                |_, _, _| panic!("登记失败不得采样"),
            )
            .unwrap_err();
            assert_eq!(error, failure);
            Ok(())
        },
        no_spawn,
    );
    assert_eq!(result.unwrap_err(), failure);
    assert_eq!(clock.elapsed.get(), Duration::ZERO);
    assert!(!active(root).unwrap());
}

#[test]
fn stopping_while_output_is_locked_reports_unsaved_samples_without_retrying() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("pressure.csv");
    let blocker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let ticker = ManualClock::new(|_| {
        let live = snapshot(root).unwrap();
        assert!(live.running);
        assert!(live.error.unwrap().contains("自动重试"));
        std::fs::write(root.join(STOP), b"stop").unwrap();
    });
    serve_at(
        root,
        &path,
        |_| Ok(()),
        |root, path, stopping| record_with(root, path, stopping, &ticker, fake_sample),
    )
    .unwrap();
    drop(blocker);
    let stopped = snapshot(root).unwrap();
    assert!(!stopped.running);
    let message = stopped.error.unwrap();
    assert!(
        message.contains("未保存") && message.contains("pressure.csv"),
        "{message}"
    );
    assert!(
        !message.contains("继续采样") && !message.contains("自动重试"),
        "{message}"
    );
    assert!(std::fs::read(path).unwrap().is_empty());
}

#[test]
fn snapshot_requires_lock_and_ready_and_reports_error_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert_eq!(
        snapshot(root).unwrap(),
        Snapshot {
            running: false,
            error: None,
            output_path: None,
        }
    );
    publish(root, READY, "123").unwrap();
    assert!(
        !snapshot(root).unwrap().running,
        "无单例锁时 READY 不代表运行"
    );

    let held = hold_service_lock(root);
    assert!(snapshot(root).unwrap().running);
    publish(root, ERROR, "").unwrap();
    assert_eq!(snapshot(root).unwrap().error, None, "空告警文件视为无告警");
    publish(root, ERROR, "被占用").unwrap();
    assert_eq!(snapshot(root).unwrap().error.as_deref(), Some("被占用"));
    drop(held);
    assert!(!snapshot(root).unwrap().running);
}

#[test]
fn exit_request_phases() {
    let stopping = AtomicBool::new(false);
    assert_eq!(exit_request(Phase::Prepare, &stopping), ["系统压力记录"]);
    assert!(exit_request(Phase::Cancel, &stopping).is_empty());
    assert!(!stopping.load(Ordering::Acquire));
    stopping.store(true, Ordering::Release);
    assert!(exit_request(Phase::Prepare, &stopping).is_empty());
    assert!(exit_request(Phase::Cancel, &stopping).is_empty());

    let stopping = AtomicBool::new(false);
    assert!(exit_request(Phase::Stop, &stopping).is_empty());
    assert!(stopping.load(Ordering::Acquire));
}

#[test]
fn tray_confirmation_and_cancel_keep_recording_until_confirmed_stop() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("pressure.csv");
    let stopping = AtomicBool::new(false);
    let clock = ManualClock::new(|elapsed| {
        if elapsed == POLL || elapsed == INTERVAL * 3 + POLL {
            assert!(root.join(READY).exists());
            assert_eq!(exit_request(Phase::Prepare, &stopping), ["系统压力记录"]);
        }
        if elapsed == INTERVAL * 2 + POLL {
            assert!(exit_request(Phase::Cancel, &stopping).is_empty());
        }
        if elapsed == INTERVAL * 4 {
            exit_request(Phase::Stop, &stopping);
        }
    });
    let mut samples = Vec::new();
    record_with(root, &path, &stopping, &clock, || {
        samples.push(clock.elapsed.get());
        let mut sample = fake_sample();
        sample.at += chrono::TimeDelta::from_std(clock.elapsed.get()).unwrap();
        sample
    })
    .unwrap();
    assert_eq!(
        samples,
        [Duration::ZERO, INTERVAL, INTERVAL * 2, INTERVAL * 3]
    );
    let contents = std::fs::read_to_string(&path).unwrap();
    assert_eq!(contents.lines().count(), 5, "{contents}");
    assert!(contents.contains("1.000,2.000,0,3.000,4.000,5.000"));
}

#[test]
fn record_skips_missed_ticks_and_honors_stop_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("pressure.csv");
    let clock = clock();
    let stopping = AtomicBool::new(false);
    let mut sample_times = Vec::new();
    record_with(root, &path, &stopping, &clock, || {
        sample_times.push(clock.elapsed.get());
        if sample_times.len() == 1 {
            clock.advance(Duration::from_secs(7));
        } else {
            std::fs::write(root.join(STOP), b"stop").unwrap();
        }
        fake_sample()
    })
    .unwrap();
    assert_eq!(sample_times, [Duration::ZERO, Duration::from_secs(9)]);
    assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 3);
}

#[test]
fn record_occupied_csv_warns_before_ready_and_recovers_all_samples() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("pressure.csv");
    File::create(&path).unwrap();
    let blocker = RefCell::new(Some(
        OpenOptions::new().write(true).share_mode(0).open(&path).unwrap(),
    ));
    let stopping = AtomicBool::new(false);
    let clock = ManualClock::new(|elapsed| {
        if elapsed == POLL {
            assert!(root.join(READY).exists(), "占用不阻止后台就绪");
            let warning = std::fs::read_to_string(root.join(ERROR)).unwrap();
            assert!(warning.contains("被占用"), "{warning}");
        }
        if elapsed == INTERVAL * 2 {
            assert!(root.join(ERROR).exists());
            drop(blocker.borrow_mut().take());
        }
        if elapsed == INTERVAL * 2 + POLL {
            assert!(!root.join(ERROR).exists(), "补写成功后才清除告警");
            stopping.store(true, Ordering::Release);
        }
    });
    let mut tick = 0;
    let (result, events) = events(|| {
        record_with(root, &path, &stopping, &clock, || {
            let mut sample = fake_sample();
            sample.at += chrono::TimeDelta::seconds(tick);
            tick += 2;
            sample
        })
    });
    result.unwrap();
    let transitions: Vec<_> = events
        .iter()
        .map(|fields| fields.event.as_str())
        .filter(|event| {
            matches!(
                *event,
                "system_pressure_retrying" | "system_pressure_started" | "system_pressure_recovered"
            )
        })
        .collect();
    assert_eq!(transitions, [
        "system_pressure_retrying",
        "system_pressure_started",
        "system_pressure_recovered",
    ]);
    let contents = std::fs::read_to_string(&path).unwrap();
    let rows: Vec<_> = contents.lines().skip(1).collect();
    assert_eq!(rows.len(), 3);
    for (index, row) in rows.iter().enumerate() {
        let at = DateTime::from_timestamp(1_800_000_000 + i64::try_from(index).unwrap() * 2, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        assert!(row.starts_with(&at), "{row}");
        assert!(row.ends_with("1.000,2.000,0,3.000,4.000,5.000"), "{row}");
    }
}

#[test]
fn record_rejects_unreadable_stop_request_before_touching_csv() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("pressure.csv");
    let result = record_with(
        &temp.path().join("非法\0路径"),
        &path,
        &AtomicBool::new(false),
        &clock(),
        fake_sample,
    );
    assert!(result.unwrap_err().contains("无法读取系统压力停止请求"));
    assert!(!path.exists());
}

struct ChildFixture<'a> {
    status: std::io::Result<Option<ExitStatus>>,
    aborted: &'a Cell<bool>,
}

impl ServiceChild for ChildFixture<'_> {
    fn id(&self) -> u32 {
        42
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        std::mem::replace(&mut self.status, Ok(None))
    }

    fn abort(&mut self) {
        self.aborted.set(true);
    }
}

fn no_spawn(_: Command) -> std::io::Result<ChildFixture<'static>> {
    panic!("不应启动独立后台")
}

fn start_independent<'a>(
    root: &Path,
    clock: &impl Clock,
    spawn: impl FnOnce(Command) -> std::io::Result<ChildFixture<'a>>,
) -> Result<Snapshot> {
    start_at(
        root,
        Some(&root.join("program.exe")),
        clock,
        || false,
        || panic!("独立后台不应激活托管实例"),
        spawn,
    )
}

#[test]
fn start_reuses_ready_service_and_reports_when_existing_service_disappears() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let held = RefCell::new(Some(hold_service_lock(root)));
    publish(root, READY, "123").unwrap();
    let reuse = |clock: &ManualClock<_>| {
        start_at(root, None, clock, || false, || panic!("不应重新激活"), no_spawn)
    };
    let clock = ManualClock::new(|_| drop(held.borrow_mut().take()));
    assert!(reuse(&clock).unwrap().running);
    remove_if_present(&root.join(READY)).unwrap();
    assert_eq!(reuse(&clock).unwrap_err(), "系统压力后台在就绪前退出");
}

#[test]
fn start_hosted_cleans_stale_markers_and_does_not_treat_warning_as_exit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    publish(root, READY, "旧后台").unwrap();
    publish(root, ERROR, "旧错误").unwrap();
    publish(root, STOP, "旧停止请求").unwrap();
    let held = RefCell::new(None);
    let output = root.join("秒启工具箱-performance.csv");
    let ticking = ManualClock::new(|_| publish(root, READY, "42").unwrap());
    let warning = format!("{} 被占用", output.display());
    let result = start_at(root, None, &ticking, || false, || {
        assert!([READY, ERROR, STOP].iter().all(|name| !root.join(name).exists()));
        held.replace(Some(hold_service_lock(root)));
        publish(root, OUTPUT, output.to_str().unwrap())?;
        publish(root, ERROR, &warning)
    }, no_spawn).unwrap();
    assert_eq!(
        result,
        Snapshot {
            running: true,
            error: Some(warning),
            output_path: Some(output.display().to_string()),
        }
    );
    assert_eq!(ticking.elapsed.get(), POLL);
}

#[test]
fn start_reports_exit_gate_hosted_failure_and_initialization_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    publish(root, ERROR, "上次错误").unwrap();
    let clock = clock();
    let paused = start_at(root, None, &clock, || true, || panic!("退出期间不应激活"), no_spawn);
    assert!(paused.unwrap_err().contains("正在退出秒启工具箱"));
    assert_eq!(snapshot(root).unwrap().error.as_deref(), Some("上次错误"));

    let failed = start_at(root, None, &clock, || false, || publish(root, ERROR, "初始化失败"), no_spawn);
    assert_eq!(failed.unwrap_err(), "初始化失败");
    let (timed_out, events) = events(|| start_at(root, None, &clock, || false, || Ok(()), no_spawn));
    assert_eq!(timed_out.unwrap_err(), "等待系统压力后台初始化超时");
    assert!(events.iter().any(|fields| {
        fields.event == "system_pressure_service_start_failed" && fields.reason == "timeout"
    }));
    assert_eq!(clock.elapsed.get(), Duration::from_secs(20));
    assert!(!snapshot(root).unwrap().running);
}

#[test]
fn start_aborts_only_unconfirmed_child_and_surfaces_start_errors() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let aborted = Cell::new(false);
    let held = RefCell::new(None);
    let clock = ManualClock::new(|_| {
        held.replace(Some(hold_service_lock(root)));
        publish(root, READY, "42").unwrap();
    });
    let (ready, events) = events(|| {
        start_independent(root, &clock, |_| {
            Ok(ChildFixture { status: Ok(None), aborted: &aborted })
        })
    });
    assert!(ready.unwrap().running);
    let launches: Vec<_> = events
        .iter()
        .map(|fields| fields.event.as_str())
        .filter(|event| {
            matches!(
                *event,
                "system_pressure_spawn_started" | "system_pressure_spawned" | "system_pressure_service_ready"
            )
        })
        .collect();
    assert_eq!(launches, [
        "system_pressure_spawn_started",
        "system_pressure_spawned",
        "system_pressure_service_ready",
    ]);
    assert!(!aborted.get(), "就绪后独立后台必须继续运行");
    drop(held.borrow_mut().take());

    let error = start_independent(root, &clock, |_| {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    });
    assert!(error.unwrap_err().starts_with("无法启动系统压力后台："));
    let error = start_independent(root, &clock, |_| {
        publish(root, ERROR, "初始化失败").unwrap();
        Ok(ChildFixture { status: Ok(Some(ExitStatus::from_raw(1))), aborted: &aborted })
    });
    assert_eq!(error.unwrap_err(), "初始化失败");
    assert!(aborted.replace(false));
    let error = start_independent(root, &clock, |_| {
        Ok(ChildFixture { status: Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)), aborted: &aborted })
    });
    assert!(error.unwrap_err().starts_with("无法查询系统压力后台启动结果："));
    assert!(aborted.get());
}

fn stop_without_independent_process(
    root: &Path,
    clock: &impl Clock,
    hosted: impl FnOnce(u32) -> bool,
) -> Result<Snapshot> {
    stop_at(
        root,
        clock,
        hosted,
        |_| panic!("无需登记外部后台进程"),
        |_, _| panic!("无需等待外部后台进程"),
        || panic!("无进程等待错误"),
    )
}

#[test]
fn stop_idle_and_hosted_services_without_opening_a_process() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let ticking = clock();
    assert!(!stop_without_independent_process(root, &ticking, |_| false).unwrap().running);
    assert!(!root.join(STOP).exists());

    let held = RefCell::new(Some(hold_service_lock(root)));
    publish(root, READY, "42").unwrap();
    let releasing = ManualClock::new(|_| {
        assert_eq!(std::fs::read_to_string(root.join(STOP)).unwrap(), "stop");
        drop(held.borrow_mut().take());
    });
    assert!(!stop_without_independent_process(root, &releasing, |pid| pid == 42).unwrap().running);
    assert!(!root.join(STOP).exists(), "停止确认后清理停止请求");
}

#[test]
fn stop_waits_for_independent_process_with_remaining_budget() {
    for (status, code) in [(WAIT_OBJECT_0, None), (WAIT_FAILED, Some(5))] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let held = RefCell::new(Some(hold_service_lock(root)));
        publish(root, READY, "42").unwrap();
        let clock = ManualClock::new(|_| drop(held.borrow_mut().take()));
        let result = stop_at(
            root,
            &clock,
            |_| false,
            |pid| {
                assert_eq!(pid, 42);
                assert!(!root.join(STOP).exists());
                // 仅用临时文件句柄代表所持资源，不打开真实进程。
                Some(File::open(root.join(READY)).unwrap().into())
            },
            |_, remaining| {
                assert!(!active(root).unwrap());
                assert_eq!(remaining, 29_950);
                status
            },
            || std::io::Error::from_raw_os_error(code.unwrap()),
        );
        if status == WAIT_OBJECT_0 {
            assert!(!result.unwrap().running);
            assert!(!root.join(STOP).exists());
        } else {
            assert_eq!(result.unwrap_err(), "等待系统压力后台进程退出超时");
            assert!(root.join(STOP).exists(), "未确认停止时不撤销请求");
        }
    }
}

#[test]
fn stop_distinguishes_request_failure_lock_failure_and_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let held = RefCell::new(Some(hold_service_lock(root)));
    publish(root, READY, "42").unwrap();
    let ticking = clock();
    let unowned = stop_at(root, &ticking, |_| false, |_| None, |_, _| unreachable!(), || unreachable!());
    assert!(unowned.unwrap_err().contains("不属于"));
    assert!(!root.join(STOP).exists(), "未经确认的会话不能收到停止标记");
    std::fs::create_dir(root.join(STOP)).unwrap();
    let request_failure = stop_without_independent_process(root, &ticking, |pid| pid == 42);
    assert!(request_failure.unwrap_err().starts_with("无法发送系统压力停止请求："));
    std::fs::remove_dir(root.join(STOP)).unwrap();
    let timeout = stop_without_independent_process(root, &ticking, |pid| pid == 42);
    assert_eq!(timeout.unwrap_err(), "等待系统压力后台停止超时");
    assert!(root.join(STOP).exists());

    let lost_lock_path = ManualClock::new(|_| {
        drop(held.borrow_mut().take());
        std::fs::remove_file(root.join(SERVICE_LOCK)).unwrap();
        std::fs::create_dir(root.join(SERVICE_LOCK)).unwrap();
    });
    let error = stop_without_independent_process(root, &lost_lock_path, |pid| pid == 42).unwrap_err();
    assert!(error.contains("无法打开系统压力锁"), "{error}");
    assert!(root.join(STOP).exists());
}

#[test]
fn status_returns_the_written_path_when_drive_appears_after_start() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let appearing_drive = root.join("D-drive");
    let fallback = root.join("临时目录");
    std::fs::create_dir(&fallback).unwrap();
    let name = "秒启工具箱-performance.csv";
    let output = fallback.join(name);
    publish(root, OUTPUT, appearing_drive.join(name).to_str().unwrap()).unwrap();
    assert!(!appearing_drive.exists());

    let ticker = ManualClock::new(|_| {
        std::fs::create_dir(&appearing_drive).unwrap();
        let live = snapshot(root).unwrap();
        assert!(live.running);
        assert_eq!(live.output_path.as_deref(), output.to_str());
        assert!(std::fs::read_to_string(&output).unwrap().contains("1.000,2.000"));
        assert!(!appearing_drive.join(name).exists());
        std::fs::write(root.join(STOP), b"stop").unwrap();
    });
    serve_at(root, &output, |_| Ok(()), |root, path, stopping| {
        record_with(root, path, stopping, &ticker, fake_sample)
    })
    .unwrap();
    let stopped = snapshot(root).unwrap();
    assert!(!stopped.running);
    assert_eq!(stopped.output_path.as_deref(), output.to_str());
}

#[test]
fn serve_releases_lock_and_preserves_csv_after_manual_stop() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("pressure.csv");
    let held = hold_service_lock(root);
    serve_at::<()>(root, &path, |_| panic!("已有后台时不监听"), |_, _, _| panic!("已有后台时不采样"))
        .unwrap();
    assert!(!path.exists());
    drop(held);

    publish(root, READY, "旧就绪").unwrap();
    publish(root, ERROR, "旧错误").unwrap();
    let ticker = ManualClock::new(|_| std::fs::write(root.join(STOP), b"stop").unwrap());
    serve_at(root, &path, |_| Ok(()), |root, path, stopping| {
        assert!(active(root).unwrap());
        assert!(!root.join(READY).exists() && !root.join(ERROR).exists());
        record_with(root, path, stopping, &ticker, fake_sample)
    }).unwrap();
    assert_eq!(snapshot(root).unwrap(), Snapshot {
        running: false,
        error: None,
        output_path: Some(path.display().to_string()),
    });
    assert!(!root.join(READY).exists());
    assert!(std::fs::read_to_string(path).unwrap().contains("1.000,2.000,0,3.000,4.000,5.000"));
}

#[test]
fn output_failure_after_readiness_stops_recording_and_preserves_previous_csv() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let output = root.join("pressure.csv");
    let preserved = root.join("previous.csv");
    let last_csv = RefCell::new(None);
    let ticker = ManualClock::new(|elapsed| {
        if elapsed == POLL {
            let live = snapshot(root).unwrap();
            assert!(live.running);
            assert_eq!(live.error, None);
            assert_eq!(live.output_path.as_deref(), output.to_str());

            let csv = std::fs::read_to_string(&output).unwrap();
            assert!(csv.contains("1.000,2.000,0,3.000,4.000,5.000"));
            *last_csv.borrow_mut() = Some(csv);
            std::fs::rename(&output, &preserved).unwrap();
            std::fs::create_dir(&output).unwrap();
        }
        if elapsed == INTERVAL * 2 {
            std::fs::write(root.join(STOP), b"stop").unwrap();
        }
    });
    let error = serve_at(
        root,
        &output,
        |_| Ok(()),
        |root, path, stopping| record_with(root, path, stopping, &ticker, fake_sample),
    )
    .unwrap_err();

    assert!(error.starts_with(&format!("无法写入系统压力文件 {}：", output.display())));
    let stopped = snapshot(root).unwrap();
    assert!(!stopped.running);
    assert_eq!(stopped.error.as_deref(), Some(error.as_str()));
    assert_eq!(stopped.output_path.as_deref(), output.to_str());
    assert!(!root.join(READY).exists());
    assert_eq!(
        std::fs::read_to_string(&preserved).unwrap(),
        last_csv.into_inner().unwrap()
    );
}

#[test]
fn serve_publishes_fatal_write_failure_and_does_not_leave_readiness() {
    for can_publish in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        if !can_publish {
            std::fs::create_dir(root.join(format!("{ERROR}.pending"))).unwrap();
        }
        publish(root, READY, "旧就绪").unwrap();
        let error = serve_at(root, root, |_| Ok(()), |root, path, stopping| {
            record_with(root, path, stopping, &WallClock, fake_sample)
        }).unwrap_err();
        assert!(error.contains("无法写入系统压力文件"));
        assert!(!active(root).unwrap() && !root.join(READY).exists());
        if can_publish {
            let state = snapshot(root).unwrap();
            assert_eq!(state.error.as_deref(), Some(error.as_str()));
            assert_eq!(state.output_path.as_deref(), root.to_str());
        } else {
            assert!(error.contains("无法保存后台错误"));
        }
    }
}
