#![allow(clippy::unwrap_used)]

use super::appender::*;
use super::format::{atom, quoted};
use super::lifecycle::*;
use super::sanitize::*;
use super::*;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::SubscriberExt;

fn workspace() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn contents(directory: &Path) -> String {
    std::fs::read_dir(directory)
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().is_file())
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .collect()
}

fn serial() -> MutexGuard<'static, ()> {
    crate::test_support::env_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 在隔离状态目录上构建与全局初始化相同的诊断 dispatch，不安装全局默认。
fn disk_dispatch(
    state_dir: &Path,
    level: LevelFilter,
) -> (
    tracing::Dispatch,
    tracing_appender::non_blocking::WorkerGuard,
) {
    let (appender, _, _) =
        open_diagnostics(Some(state_dir), RetentionWait::Blocking, fallback_directory).unwrap();
    let (writer, worker) = tracing_appender::non_blocking(ObservedWriter::new(appender));
    let dropped = writer.error_counter();
    (
        build_dispatch(BoundedRecords(writer), dropped, level, None),
        worker,
    )
}

fn with_disk_log<R>(state_dir: &Path, level: LevelFilter, run: impl FnOnce() -> R) -> R {
    let (dispatch, worker) = disk_dispatch(state_dir, level);
    let result = tracing::dispatcher::with_default(&dispatch, run);
    drop(worker);
    result
}

struct StateOverride {
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl StateOverride {
    fn new(root: &Path) -> Self {
        let previous = [
            "JCHTOOLS_TEST_STATE_DIR",
            "JCHTOOLS_MARKDOWN_TEST_ASSET_ROOT",
        ]
        .into_iter()
        .map(|key| (key, std::env::var_os(key)))
        .collect::<Vec<_>>();
        std::env::set_var("JCHTOOLS_TEST_STATE_DIR", root);
        std::env::remove_var("JCHTOOLS_MARKDOWN_TEST_ASSET_ROOT");
        Self { previous }
    }
}

impl Drop for StateOverride {
    fn drop(&mut self) {
        for (key, value) in &self.previous {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[derive(Clone)]
struct VecWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for VecWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for VecWriter {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn gui_handoff_preserves_early_events_and_redacts_panic_records() {
    let temp = workspace();
    let state = temp.path().to_owned();
    let directory = state.join(LOG_DIR);
    std::fs::create_dir(&directory).unwrap();
    let old = directory.join("jchtools.log.2026-01-01");
    let history = std::fs::File::create(&old).unwrap();
    history
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(SystemTime::now() - Duration::from_hours(16 * 24)),
        )
        .unwrap();
    drop(history);
    let lock = std::fs::File::create(directory.with_extension("retention.lock")).unwrap();
    lock.lock().unwrap();

    let (send, receive) = std::sync::mpsc::channel();
    let (release, handoff) = std::sync::mpsc::channel();
    let producer_state = state.clone();
    let producer = std::thread::spawn(move || {
        let (guard, _subscription) = init_gui_with(
            Some(producer_state.clone()),
            || Ok("debug".to_owned()),
            |dispatch| Some(tracing::dispatcher::set_default(&dispatch)),
        )
        .unwrap();
        {
            let span = operation_span_with_id("gui", "launch", "gui-lock-probe");
            let _entered = span.enter();
            tracing::error!(event = "early_gui_failure", "recorded before handoff");
            #[cfg(feature = "perf-tracing")]
            {
                let _perf = tracing::info_span!(target: "perf", "gui_before_handoff").entered();
            }
        }
        assert!(old.exists(), "交接前不得打开主目录执行保留期");
        #[cfg(feature = "perf-tracing")]
        assert!(!producer_state.join(crate::perf::LOG_DIR).exists());
        send.send(()).unwrap();
        handoff.recv().unwrap();
        guard.start();
        guard.start();
        tracing::error!(event = "late_gui_failure", "recorded after handoff");
        record_panic(
            &"synthetic OCR payload C:/synthetic/private-image.png",
            Some(std::panic::Location::caller()),
        );
        record_panic(&42, None);
        drop(guard);
    });
    receive
        .recv_timeout(Duration::from_secs(2))
        .expect("接入不能等待保留锁");
    lock.unlock().unwrap();
    release.send(()).unwrap();
    producer.join().unwrap();

    assert!(
        !directory.join("jchtools.log.2026-01-01").exists(),
        "交接打开主目录后应清理过期历史"
    );
    let logs = contents(&directory);
    let early = logs
        .lines()
        .find(|line| line.contains("event=early_gui_failure"))
        .unwrap();
    assert!(early.contains("operation_id=\"gui-lock-probe\""));
    assert!(
        logs.find("event=early_gui_failure").unwrap()
            < logs.find("event=late_gui_failure").unwrap()
    );
    let expected_mode = if cfg!(debug_assertions) {
        "debug-assertions-enabled"
    } else {
        "debug-assertions-disabled"
    };
    let started = logs
        .lines()
        .find(|line| line.contains("event=application_started"))
        .unwrap();
    assert!(
        started.contains(&format!("mode=\"{expected_mode}\"")),
        "{started}"
    );
    assert_eq!(logs.matches("event=application_panicked").count(), 2);
    assert!(logs.contains("payload_kind=\"opaque\""));
    assert!(logs.contains("payload_kind=\"string\""));
    assert!(logs.contains("location=\"tests.rs:"));
    assert!(logs.contains("进程 panic"));
    assert!(!logs.contains("synthetic OCR payload"));
    assert!(!logs.contains("private-image.png"));
    #[cfg(feature = "perf-tracing")]
    assert!(contents(&crate::perf::log_directory(&state)).contains("gui_before_handoff"));
}

#[test]
fn gui_drop_releases_handoff_and_flushes_fallback_while_primary_is_locked() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir(&directory).unwrap();
    let lock = std::fs::File::create(directory.with_extension("retention.lock")).unwrap();
    lock.lock().unwrap();
    let (guard, _subscription) = init_gui_with(
        Some(temp.path().to_owned()),
        || Ok("warning".to_owned()),
        |dispatch| Some(tracing::dispatcher::set_default(&dispatch)),
    )
    .unwrap();
    tracing::warn!(event = "queued_before_drop", "queued before first frame");
    let fallback = temp.path().join("logs-fallback");
    assert!(!fallback.exists());
    drop(guard);
    lock.unlock().unwrap();
    let logs = contents(&fallback);
    assert!(
        logs.contains("event=diagnostic_directory_fallback") && logs.contains("TimedOut"),
        "{logs}"
    );
    assert!(logs.contains("event=queued_before_drop"), "{logs}");
    assert!(!logs.contains("event=application_started"), "{logs}");
    assert!(contents(&directory).is_empty());
}

#[test]
fn synchronous_startup_flushes_retention_and_fallback_diagnostics() {
    let temp = workspace();
    std::fs::write(temp.path().join(LOG_DIR), b"occupied").unwrap();
    let fallback = temp.path().join("logs-fallback");
    std::fs::create_dir(&fallback).unwrap();
    let history = std::fs::File::create(fallback.join("jchtools.log.2020-01-01")).unwrap();
    history
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(SystemTime::now() - Duration::from_secs(20 * 86400)),
        )
        .unwrap();
    drop(history);
    let (guard, _subscription) = init_at_with(
        Some(temp.path()),
        fallback_directory,
        || Ok("debug".to_owned()),
        |dispatch| Some(tracing::dispatcher::set_default(&dispatch)),
    )
    .unwrap();
    tracing::warn!(event = "startup_work", "warning in synchronous startup");
    drop(guard);
    let logs = contents(&fallback);
    for event in [
        "application_started",
        "diagnostic_directory_fallback",
        "diagnostic_retention_completed",
        "startup_work",
        "application_stopped",
    ] {
        assert!(logs.contains(&format!("event={event}")), "{logs}");
    }
    assert!(logs.contains("removed_count=1"), "{logs}");
    assert!(!fallback.join("jchtools.log.2020-01-01").exists());
    assert_eq!(
        std::fs::read(temp.path().join(LOG_DIR)).unwrap(),
        b"occupied"
    );
}

#[test]
fn unresolved_state_directory_still_writes_redacted_fallback_logs() {
    let temp = workspace();
    let fallback = temp.path().join("logs-fallback");
    let (guard, _subscription) = init_at_with(
        None,
        |_| Some(fallback.clone()),
        || Ok("debug".to_owned()),
        |dispatch| Some(tracing::dispatcher::set_default(&dispatch)),
    )
    .unwrap();
    tracing::error!(
        event = "fallback_work_failed",
        password = "synthetic-fallback-password",
        endpoint = "https://api.example.test/v1?token=synthetic-fallback-query",
        "后台操作失败"
    );
    drop(guard);

    let errors = std::fs::read_to_string(fallback.join("error.log")).unwrap();
    let state_error = errors
        .lines()
        .find(|line| line.contains("event=state_directory_failed"))
        .unwrap();
    assert!(state_error.contains("stage=\"resolve\""), "{state_error}");
    assert!(
        state_error.contains("error_type=\"state_directory_unavailable\""),
        "{state_error}"
    );
    assert!(errors.contains("event=fallback_work_failed"), "{errors}");
    assert!(errors.contains("password=\"[redacted]\""), "{errors}");
    let logs = contents(&fallback);
    assert!(!logs.contains("synthetic-fallback-password"), "{logs}");
    assert!(!logs.contains("synthetic-fallback-query"), "{logs}");
    assert!(!temp.path().join(LOG_DIR).exists());
}

#[test]
fn rejected_subscriber_never_publishes_a_startup_record() {
    let temp = workspace();
    assert!(init_at_with(
        Some(temp.path()),
        fallback_directory,
        || Ok("debug".into()),
        |_| None::<()>
    )
    .is_none());
    assert!(contents(&temp.path().join(LOG_DIR)).is_empty());
    let gui = workspace();
    assert!(init_gui_with(
        Some(gui.path().to_owned()),
        || Ok("debug".into()),
        |_| None::<()>
    )
    .is_none());
    assert!(
        !gui.path().join(LOG_DIR).exists(),
        "未接入的 GUI 日志不应初始化目录"
    );
}

#[test]
fn diagnostic_queue_loss_is_reported_once_with_count() {
    let handoff = Arc::new(std::sync::OnceLock::new());
    let blocked = DeferredWriter::new(&handoff, || Some(io::sink()));
    let (mut writer, worker) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .buffered_lines_limit(1)
        .finish(blocked);
    for _ in 0..4 {
        writer.write_all(b"queued").unwrap();
    }
    let dropped = writer.error_counter();
    let count = dropped.dropped_lines();
    handoff.set(()).unwrap();
    assert!(count >= 2);
    let captured = Arc::new(Mutex::new(Vec::new()));
    let dispatch = build_dispatch(
        VecWriter(captured.clone()),
        dropped.clone(),
        LevelFilter::INFO,
        None,
    );
    tracing::dispatcher::with_default(&dispatch, || {
        tracing::info!(event = "following_event", "first");
        tracing::info!(event = "following_event", "second");
        drop(Guard {
            workers: vec![worker],
            dropped,
            started: Instant::now(),
        });
    });
    let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert_eq!(
        logs.matches("event=diagnostic_queue_dropped").count(),
        1,
        "{logs}"
    );
    assert!(logs.contains(&format!("dropped_lines={count}")), "{logs}");
    assert_eq!(logs.matches("event=following_event").count(), 2, "{logs}");
    let stopped = logs
        .lines()
        .find(|line| line.contains("event=application_stopped"))
        .unwrap();
    assert!(
        stopped.contains(&format!("dropped_lines={count}")),
        "{stopped}"
    );
}

#[test]
fn scoped_format_keeps_numeric_types_and_redacts_sensitive_numeric_fields() {
    let temp = workspace();
    with_disk_log(temp.path(), LevelFilter::DEBUG, || {
        tracing::warn!(
            component = %"example component", event = %"mixed fields",
            delta = -4_i64, small = 3_u64, big_unsigned = u128::MAX, big_signed = i128::MIN,
            ready = true, ratio = 1.25_f64, token = 357912_u64, pid = 245789_u64,
            "typed diagnostic"
        );
    });
    let text = std::fs::read_to_string(temp.path().join(LOG_DIR).join("warn.log")).unwrap();
    assert!(
        text.contains("component=\"example component\"") && text.contains("event=\"mixed fields\""),
        "{text}"
    );
    for field in [
        "delta=-4".to_owned(),
        "small=3".to_owned(),
        format!("big_unsigned={}", u128::MAX),
        format!("big_signed={}", i128::MIN),
        "ready=true".to_owned(),
        "ratio=1.25".to_owned(),
        "token=\"[redacted]\"".to_owned(),
    ] {
        assert!(text.contains(&field), "{text}");
    }
    assert!(
        !text.contains("357912") && !text.contains("pid=245789"),
        "{text}"
    );
}

#[test]
fn open_diagnostics_uses_fallback_and_reports_blocked_directories() {
    let temp = workspace();
    std::fs::write(temp.path().join(LOG_DIR), b"blocked").unwrap();
    let (mut appender, _, fallback_error) = open_diagnostics(
        Some(temp.path()),
        RetentionWait::Blocking,
        fallback_directory,
    )
    .unwrap();
    assert!(fallback_error.is_some());
    assert_eq!(appender.directory, temp.path().join("logs-fallback"));
    appender
        .append(1, info_record("fallback-record", 0).as_bytes())
        .unwrap();
    drop(appender);
    assert_eq!(
        std::fs::read(temp.path().join(LOG_DIR)).unwrap(),
        b"blocked"
    );
    assert!(contents(&temp.path().join("logs-fallback")).contains("event=fallback-record"));

    let both = workspace();
    std::fs::write(both.path().join(LOG_DIR), b"blocked").unwrap();
    std::fs::write(both.path().join("logs-fallback"), b"blocked").unwrap();
    assert!(open_diagnostics(
        Some(both.path()),
        RetentionWait::Blocking,
        fallback_directory
    )
    .is_none());
    assert!(open_diagnostics(None, RetentionWait::Blocking, fallback_directory).is_none());

    let healthy = workspace();
    let (appender, _, fallback_error) = open_diagnostics(
        Some(healthy.path()),
        RetentionWait::Blocking,
        fallback_directory,
    )
    .unwrap();
    assert_eq!(appender.directory, healthy.path().join(LOG_DIR));
    assert!(fallback_error.is_none());
}

#[test]
fn gui_startup_open_writes_started_fallback_and_retention_records() {
    // 正常打开：启动记录补齐目录，过期历史被清理并写入保留期记录。
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir_all(&directory).unwrap();
    let old = directory.join("jchtools.log.2026-01-01");
    let history = std::fs::File::create(&old).unwrap();
    history
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(SystemTime::now() - Duration::from_hours(16 * 24)),
        )
        .unwrap();
    drop(history);
    let startup = GuiStartup::new(Instant::now(), LevelFilter::INFO);
    assert!(startup.started_record.contains("event=application_started"));
    let expected_mode = if cfg!(debug_assertions) {
        "debug-assertions-enabled"
    } else {
        "debug-assertions-disabled"
    };
    assert!(startup.started_record.contains(expected_mode));
    let mut writer = startup.open(Some(temp.path()), LevelFilter::INFO).unwrap();
    writer.flush().unwrap();
    drop(writer);
    assert!(!old.exists());
    let logs = contents(&directory);
    assert!(logs.contains("event=application_started"), "{logs}");
    assert!(
        logs.contains("event=diagnostic_retention_completed"),
        "{logs}"
    );

    // ERROR 阈值：不生成启动记录。
    let quiet = workspace();
    let startup = GuiStartup::new(Instant::now(), LevelFilter::ERROR);
    assert!(startup.started_record.is_empty());
    let mut writer = startup
        .open(Some(quiet.path()), LevelFilter::ERROR)
        .unwrap();
    writer.flush().unwrap();
    drop(writer);
    assert_eq!(contents(&quiet.path().join(LOG_DIR)), "");

    // 主目录不可用：WARN 阈值写回退记录，ERROR 阈值不写。
    let fallback_temp = workspace();
    std::fs::write(fallback_temp.path().join(LOG_DIR), b"blocked").unwrap();
    let startup = GuiStartup::new(Instant::now(), LevelFilter::WARN);
    let mut writer = startup
        .open(Some(fallback_temp.path()), LevelFilter::WARN)
        .unwrap();
    writer.flush().unwrap();
    drop(writer);
    let fallback_logs = contents(&fallback_temp.path().join("logs-fallback"));
    // WARN 阈值不生成启动记录（仅 INFO 及以上），但回退告警仍须写出。
    assert!(
        !fallback_logs.contains("event=application_started"),
        "{fallback_logs}"
    );
    assert!(
        fallback_logs.contains("event=diagnostic_directory_fallback"),
        "{fallback_logs}"
    );

    let quiet_fallback = workspace();
    std::fs::write(quiet_fallback.path().join(LOG_DIR), b"blocked").unwrap();
    let startup = GuiStartup::new(Instant::now(), LevelFilter::ERROR);
    let mut writer = startup
        .open(Some(quiet_fallback.path()), LevelFilter::ERROR)
        .unwrap();
    writer.flush().unwrap();
    drop(writer);
    assert_eq!(contents(&quiet_fallback.path().join("logs-fallback")), "");

    // 两处目录都不可用时返回 None 而不是 panic。
    let blocked = workspace();
    std::fs::write(blocked.path().join(LOG_DIR), b"blocked").unwrap();
    std::fs::write(blocked.path().join("logs-fallback"), b"blocked").unwrap();
    let startup = GuiStartup::new(Instant::now(), LevelFilter::INFO);
    assert!(startup
        .open(Some(blocked.path()), LevelFilter::INFO)
        .is_none());
}

#[test]
fn deferred_writer_waits_for_handoff_and_opens_once() {
    let ready = Arc::new(std::sync::OnceLock::new());
    let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sink = Arc::new(Mutex::new(Vec::new()));
    let (started_send, started_recv) = std::sync::mpsc::channel::<()>();
    let (done_send, done_recv) = std::sync::mpsc::channel::<()>();
    let thread_ready = Arc::clone(&ready);
    let thread_opened = Arc::clone(&opened);
    let thread_sink = Arc::clone(&sink);
    let mut writer = DeferredWriter::new(&thread_ready, move || {
        thread_opened.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(VecWriter(thread_sink))
    });
    // 首次打开前 flush 是无操作。
    writer.flush().unwrap();
    let producer = std::thread::spawn(move || {
        assert!(started_send.send(()).is_ok());
        writer.write_all(b"abc").unwrap();
        writer.write_all(b"de").unwrap();
        writer.flush().unwrap();
        assert!(done_send.send(()).is_ok());
    });
    started_recv.recv().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    assert!(done_recv.try_recv().is_err(), "交接前写入必须等待");
    assert_eq!(opened.load(std::sync::atomic::Ordering::Relaxed), 0);
    ready.set(()).unwrap();
    done_recv
        .recv_timeout(Duration::from_secs(2))
        .expect("交接后写入应完成");
    producer.join().unwrap();
    assert_eq!(opened.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(sink.lock().unwrap().as_slice(), b"abcde");
}

#[test]
fn scoped_warns_errors_and_debug_quoted_credentials_reach_disk() {
    let temp = workspace();
    with_disk_log(temp.path(), LevelFilter::DEBUG, || {
        tracing::debug!(event = "probe_debug", "p10-debug-marker");
        tracing::info!(event = "probe_info", "p10-info-marker");
        tracing::warn!(event = "probe_warning", "p10-warn-marker");
        tracing::error!(event = "probe_error", path = "probe", "p10-error-marker");
        let detail =
            r#"{"api_key":"synthetic-private-key","password":"synthetic-private-password"}"#;
        tracing::error!(event = "debug_credential_probe", ?detail, "去敏探针");
    });
    let directory = temp.path().join(LOG_DIR);
    assert_eq!(directory.read_dir().unwrap().count(), 4);
    for level in ["debug", "info", "warn", "error"] {
        let found = std::fs::read_to_string(directory.join(format!("{level}.log"))).unwrap();
        assert!(found.contains(&format!("p10-{level}-marker")), "{found}");
        let prefix = format!(
            " [{}] [{}] thread_id=",
            service_name(),
            level.to_uppercase()
        );
        assert!(
            found.lines().all(|line| line[27..].starts_with(&prefix)),
            "{found}"
        );
        assert_eq!(found.matches("-marker").count(), 1, "{found}");
    }
    let captured = contents(&directory);
    assert!(captured.contains("event=debug_credential_probe"));
    assert!(captured.contains("[redacted]"));
    assert!(!captured.contains("synthetic-private-key"));
    assert!(!captured.contains("synthetic-private-password"));
}

#[test]
fn scoped_disk_records_are_single_line_correlated_and_redacted() {
    let temp = workspace();
    let (dispatch, worker) = disk_dispatch(temp.path(), LevelFilter::DEBUG);
    let thread_dispatch = dispatch.clone();
    tracing::dispatcher::with_default(&dispatch, || {
        let parent = operation_span_with_id("probe", "parent", "parent-probe-id");
        let _entered = parent.enter();
        let child = operation_span_with_id("probe", "child", "child-probe-id");
        let child_entered = child.enter();
        tracing::info!(event = "probe_started", display = %"first\nsecond\r\0", debug = ?"third\nfourth", password = "private-password", endpoint = "https://user:private-userinfo@example.invalid/a?token=private-query#private-fragment", detail = "Authorization: Bearer private-bearer", "诊断开始\n裸续行不允许");
        tracing::warn!(
            event = "probe_failed",
            stage = "connect",
            error_code = 10061,
            elapsed_ms = 7_u64,
            "诊断连接失败"
        );
        drop(child_entered);
        tracing::info!(event = "probe_completed", count = 2_u64, "诊断完成");
        let thread_span = parent.clone();
        std::thread::spawn(move || {
            tracing::dispatcher::with_default(&thread_dispatch, || {
                thread_span.in_scope(|| {
                    tracing::info!(
                        event = "probe_thread_completed",
                        token = 987_654_321_u64,
                        "关联线程已完成"
                    );
                });
            });
        })
        .join()
        .unwrap();
    });
    drop(worker);
    let text = contents(&temp.path().join(LOG_DIR));
    for line in text.lines() {
        let timestamp = line.split_whitespace().next().unwrap();
        assert!(timestamp.ends_with('Z') && timestamp.split('.').nth(1).unwrap().len() >= 4);
        assert!(!line.contains(" pid="));
        assert!(line.ends_with(&format!(" run_id={:016x}", diagnostic_run_id())));
        assert!(
            line.contains(&format!(" [{}] [", service_name()))
                && line.contains(" thread_id=")
                && line.contains(" component=")
                && line.contains(" event=")
        );
        assert!(!line.chars().any(char::is_control));
    }
    assert!(
        text.contains("event=probe_started")
            && text.contains("event=probe_failed")
            && text.contains("event=probe_completed")
    );
    let failed = text
        .lines()
        .find(|line| line.contains("event=probe_failed"))
        .unwrap();
    assert!(
        failed.contains("parent-probe-id")
            && failed.contains("child-probe-id")
            && failed.contains("stage=\"connect\"")
            && failed.contains("error_code=10061")
            && failed.contains("elapsed_ms=7")
    );
    for secret in [
        "private-password",
        "private-userinfo",
        "private-query",
        "private-fragment",
        "private-bearer",
    ] {
        assert!(!text.contains(secret), "凭据泄漏：{secret}");
    }
    let thread_event = text
        .lines()
        .find(|line| line.contains("event=probe_thread_completed"))
        .unwrap();
    assert!(thread_event.contains("parent-probe-id") && !thread_event.contains("987654321"));
    assert!(text.contains("https://example.invalid/a"));
}

/// 覆盖 P-10：真实 tracing 的主 EXE target 必须在默认级别落盘，放行不能扩大到第三方正文。
#[test]
fn scoped_main_binary_targets_reach_disk_without_credentials() {
    let temp = workspace();
    with_disk_log(temp.path(), LevelFilter::DEBUG, || {
        tracing::info!(event = "review_f35_control", "默认日志初始化成功");
        tracing::error!(
            target: "JchTools",
            component = "xberg_broker",
            event = "review_f35_application_failed",
            stage = "serve",
            error_type = "broker_failure",
            exit_code = 1,
            password = "review-f35-private-password",
            endpoint = "https://private-user:review-f35-private-userinfo@example.invalid/broker?token=review-f35-private-query#review-f35-private-fragment",
            detail = "Authorization: Bearer review-f35-private-bearer",
            "主程序异常退出"
        );
        tracing::error!(
            target: "JchTools::background",
            event = "review_f35_nested_failure",
            exit_code = 1,
            "主程序子模块异常退出"
        );
        tracing::info!(
            target: "jchtools_background::service",
            event = "background_ready",
            "统一后台已就绪"
        );
        tracing::error!(
            target: "third_party_engine",
            event = "review_f35_foreign_body",
            "review-f35-private-ocr-body"
        );
        tracing::error!(
            target: "JchTools_dependency",
            event = "review_f35_lookalike_body",
            "review-f35-private-lookalike-body"
        );
    });
    let captured = contents(&temp.path().join(LOG_DIR));
    assert!(
        captured.contains("event=review_f35_control"),
        "必须实际启用默认 INFO 诊断"
    );
    assert!(captured.contains("event=background_ready"));
    let failure = captured
        .lines()
        .find(|line| line.contains("event=review_f35_application_failed"))
        .expect("主 EXE target=JchTools 的 ERROR 不能在过滤器处静默丢失");
    assert!(failure.contains("[ERROR]") && failure.contains("exit_code=1"));
    assert!(
        failure.contains("stage=\"serve\"") && failure.contains("error_type=\"broker_failure\"")
    );
    assert!(failure.contains("https://example.invalid/broker"));
    assert_eq!(
        captured
            .lines()
            .filter(|line| line.contains("event=review_f35_nested_failure"))
            .count(),
        1,
        "主程序子模块必须使用同一诊断策略"
    );
    for private in [
        "review-f35-private-password",
        "private-user",
        "review-f35-private-userinfo",
        "review-f35-private-query",
        "review-f35-private-fragment",
        "review-f35-private-bearer",
        "review-f35-private-ocr-body",
        "review-f35-private-lookalike-body",
        "review_f35_foreign_body",
        "review_f35_lookalike_body",
    ] {
        assert!(!captured.contains(private), "诊断隐私泄漏：{private}");
    }
}

/// 覆盖 P-10：WARNING 阈值仍保留操作上下文，但不输出 INFO 事件。
#[test]
fn scoped_warning_threshold_preserves_operation_correlation() {
    let temp = workspace();
    with_disk_log(temp.path(), LevelFilter::WARN, || {
        let span = operation_span_with_id("probe", "warning_threshold", "warning-probe-id");
        span.in_scope(|| {
            tracing::info!(event = "filtered_info_probe", "此事件必须被过滤");
            tracing::warn!(
                event = "correlated_warning_probe",
                "此异常必须保留操作上下文"
            );
        });
    });
    let captured = contents(&temp.path().join(LOG_DIR));
    let warning = captured
        .lines()
        .find(|line| line.contains("event=correlated_warning_probe"))
        .unwrap();
    assert!(warning.contains("warning-probe-id"));
    assert!(warning.contains("operation=\"warning_threshold\""));
    assert!(!captured.contains("event=filtered_info_probe"));
}

/// 覆盖 P-10：显式 INFO 配置必须记录设置操作开始、成功终态和耗时。
#[test]
fn scoped_settings_operations_are_observable_at_info_level() {
    let _serial = serial();
    let temp = workspace();
    let _override = StateOverride::new(temp.path());
    with_disk_log(temp.path(), LevelFilter::INFO, || {
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::write(runtime.join("xberg.exe"), b"settings logging fixture").unwrap();
        crate::xberg_settings::settings().unwrap();
        crate::xberg_settings::save_bundled_directory(&runtime).unwrap();
    });
    let captured = contents(&temp.path().join(LOG_DIR));
    for operation in ["read_sources", "save_source"] {
        let events: Vec<_> = captured
            .lines()
            .filter(|line| line.contains(&format!("operation=\"{operation}\"")))
            .collect();
        let started = events
            .iter()
            .find(|line| line.contains("event=settings_operation_started"))
            .unwrap();
        let completed = events
            .iter()
            .find(|line| line.contains("event=settings_operation_completed"))
            .unwrap();
        let correlation = started
            .split_whitespace()
            .find(|field| field.starts_with("operation_id="))
            .unwrap();
        assert!(started.contains("[INFO]"));
        assert!(completed.contains("[INFO]"));
        assert!(completed.contains("elapsed_ms="));
        assert!(completed.contains(correlation));
    }
}

#[test]
fn debug_settings_diagnostics_distinguish_missing_selected_and_failed_loads() {
    let _serial = serial();
    let temp = workspace();
    let _override = StateOverride::new(temp.path());
    with_disk_log(temp.path(), LevelFilter::DEBUG, || {
        use crate::xberg_settings::{load, open, save_source, settings, Source};

        assert_eq!(load().unwrap(), None);
        let runtime = temp.path().join("downloaded");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::write(runtime.join("xberg.exe"), b"runtime marker").unwrap();
        save_source(Source::Downloaded, &runtime).unwrap();
        assert_eq!(
            settings().unwrap().directory(),
            Some(runtime.canonicalize().unwrap().as_path())
        );
        assert_eq!(load().unwrap(), Some(runtime.canonicalize().unwrap()));
        open(temp.path())
            .unwrap()
            .execute(
                "UPDATE app_settings SET value=x'ff' WHERE key='xberg_directory'",
                [],
            )
            .unwrap();
        assert!(load().is_err_and(|error| error.contains("读取 Xberg 配置失败")));
    });
    let directory = temp.path().join(LOG_DIR);
    let debug = std::fs::read_to_string(directory.join("debug.log")).unwrap();
    for configured in ["configured=false", "configured=true"] {
        assert!(
            debug
                .lines()
                .any(|line| line.contains("event=settings_loaded") && line.contains(configured)),
            "{debug}"
        );
    }
    assert!(
        debug.lines().any(|line| {
            line.contains("event=settings_sources_loaded")
                && line.contains("source=\"downloaded\"")
                && line.contains("downloaded_present=true")
                && line.contains("custom_present=false")
        }),
        "{debug}"
    );
    let errors = std::fs::read_to_string(directory.join("error.log")).unwrap();
    assert!(
        errors.lines().any(|line| {
            line.contains("event=settings_storage_failed")
                && line.contains("stage=\"read_directory\"")
        }),
        "{errors}"
    );
}

#[test]
fn scoped_configuration_trace_keeps_identity_and_omits_credentials() {
    let temp = workspace();
    with_disk_log(temp.path(), LevelFilter::DEBUG, || {
        let _ = environment_var("JCHTOOLS_FIXTURE_MISSING_VALUE");
        let mut command = std::process::Command::new(r"C:\Users\Alice\tool.exe");
        command
            .env("USERNAME", "Alice")
            .env(
                "HTTP_PROXY",
                "http://bob:private-key@server.internal:3128/path?code=secret-value",
            )
            .env("PRIVATE_CREDENTIAL", "hidden-credential")
            .env_remove("HF_HOME");
        child_environment(&command, "test-request");
        let proxy = crate::system_proxy::SystemProxy::from_registry_values(
            1,
            Some("proxy.internal:8080"),
            Some("*.local"),
        );
        assert_eq!(
            proxy.endpoint_for_url("https://host.local/query?secret-value"),
            None
        );
        assert!(proxy
            .endpoint_for_url("https://bob:private-key@remote.internal/a")
            .is_some());
    });
    let captured = contents(&temp.path().join(LOG_DIR));
    for expected in [
        "environment_read_started",
        "environment_read_completed",
        "missing",
        "child_environment_configured",
        "test-request",
        "Alice",
        "server.internal:3128",
        "remove",
        "proxy_selection_started",
        "proxy_selection_completed",
        "bypass",
        "host.local",
        "remote.internal",
        "proxy.internal:8080",
    ] {
        assert!(captured.contains(expected), "缺少字段 {expected}");
    }
    for secret in ["private-key", "secret-value", "hidden-credential", "bob:"] {
        assert!(!captured.contains(secret), "诊断日志泄露凭据");
    }
}

#[test]
fn log_level_source_reports_each_configuration_state() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(VecWriter(captured.clone())),
        ),
    );
    tracing::dispatcher::with_default(&dispatch, || {
        log_level_source(&Err(std::env::VarError::NotPresent), LevelFilter::DEBUG);
        log_level_source(&Ok(String::new()), LevelFilter::DEBUG);
        log_level_source(&Ok("warning".to_string()), LevelFilter::WARN);
        log_level_source(&Ok("bogus".to_string()), LevelFilter::DEBUG);
    });
    let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    for state in ["missing", "empty", "configured", "invalid"] {
        assert!(
            text.contains(&format!("state={state}"))
                || text.contains(&format!("state=\"{state}\"")),
            "缺少状态 {state}：{text}"
        );
    }
}

#[cfg(windows)]
#[test]
fn log_level_source_reports_non_unicode_configuration() {
    use std::os::windows::ffi::OsStringExt;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(VecWriter(captured.clone())),
        ),
    );
    tracing::dispatcher::with_default(&dispatch, || {
        log_level_source(
            &Err(std::env::VarError::NotUnicode(OsString::from_wide(&[
                0xD800,
            ]))),
            LevelFilter::DEBUG,
        );
    });
    let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(text.contains("non_unicode"), "{text}");
}

#[test]
fn hold_and_flush_before_exit_flush_each_guard_once() {
    let first = workspace();
    let second = workspace();
    let start = |root: &Path| {
        init_at_with(
            Some(root),
            fallback_directory,
            || Ok("info".to_owned()),
            |dispatch| Some(tracing::dispatcher::set_default(&dispatch)),
        )
        .unwrap()
    };
    let (first_guard, _first_subscription) = start(first.path());
    let flush = FlushOnDrop;
    tracing::info!(event = "before_replacement");
    hold_for_process(first_guard);
    let first_dispatch = tracing::dispatcher::get_default(Clone::clone);

    let (second_guard, _second_subscription) = start(second.path());
    tracing::dispatcher::with_default(&first_dispatch, || hold_for_process(second_guard));
    let replaced = contents(&first.path().join(LOG_DIR));

    tracing::info!(event = "before_exit");
    drop(flush);
    flush_before_exit();
    let exited = contents(&second.path().join(LOG_DIR));

    for (logs, event) in [(&replaced, "before_replacement"), (&exited, "before_exit")] {
        assert!(logs.contains(&format!("event={event}")), "{logs}");
        assert_eq!(
            logs.matches("event=application_stopping").count(),
            1,
            "{logs}"
        );
        assert_eq!(
            logs.matches("event=application_stopped").count(),
            1,
            "{logs}"
        );
    }
}

#[test]
fn bounded_records_summarizes_only_oversized_lines() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let (writer, worker) = tracing_appender::non_blocking(VecWriter(Arc::clone(&sink)));
    let mut records = BoundedRecords(writer);
    let oversized = format!("3{}", info_record("big-event", RECORD_LIMIT + 4096));
    assert!(oversized.len() > RECORD_LIMIT + 1);
    records.write_all(oversized.as_bytes()).unwrap();
    records.flush().unwrap();
    drop(worker);
    let captured = sink.lock().unwrap();
    let text = String::from_utf8(captured.clone()).unwrap();
    assert!(text.contains("component=\"测试\""), "{text}");
    assert!(text.contains("truncated=true"), "{text}");
    assert!(
        text.len() < RECORD_LIMIT,
        "摘要必须有界，实际 {}",
        text.len()
    );
}

#[test]
fn bounded_records_rejects_unsummarizable_oversized_line() {
    let (writer, _worker) = tracing_appender::non_blocking(io::sink());
    let mut records = BoundedRecords(writer);
    let bogus = format!("3{}\n", "x".repeat(RECORD_LIMIT + 10));
    assert!(records.write_all(bogus.as_bytes()).is_err());
}

#[test]
fn observed_writer_rejects_invalid_records_and_reports_drain_failure() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let ready = Arc::new(std::sync::OnceLock::new());
    ready.set(()).unwrap();
    let mut writer = DeferredWriter::new(&ready, || Some(ObservedWriter::new(appender)));
    assert!(writer.write_all(b"9abc\n").is_err(), "未知级别标记必须拒绝");
    assert!(
        writer.write_all(b"1no-newline").is_err(),
        "缺少换行结尾必须拒绝"
    );
    let oversized = format!("1{}\n", "x".repeat(RECORD_LIMIT));
    assert!(
        writer.write_all(oversized.as_bytes()).is_err(),
        "超限记录必须拒绝"
    );
    let valid = format!("1{}", info_record("still-works", 0));
    writer.write_all(valid.as_bytes()).unwrap();
    writer.flush().unwrap();
    assert!(std::fs::read_to_string(directory.join("info.log"))
        .unwrap()
        .contains("event=still-works"));

    let info = directory.join("info.log");
    let foreign_record = b"other-writer-record\n";
    std::fs::write(&info, foreign_record).unwrap();
    let blocked = format!("1{}", info_record("blocked-record", 0));
    let unaffected = format!(
        "3{}",
        info_record("unaffected-error", 0).replacen(" [INFO]", " [ERROR]", 1)
    );
    assert_eq!(writer.write(blocked.as_bytes()).unwrap(), blocked.len());
    writer.write_all(unaffected.as_bytes()).unwrap();
    assert!(writer.flush().is_err(), "同名文件归属不符时刷盘必须失败");
    assert_eq!(std::fs::read(&info).unwrap(), foreign_record);
    assert!(std::fs::read_to_string(directory.join("error.log"))
        .unwrap()
        .contains("event=unaffected-error"));

    std::fs::remove_file(&info).unwrap();
    let recovered = info_record("recovered-record", 0);
    writer
        .write_all(format!("1{recovered}").as_bytes())
        .unwrap();
    writer.flush().unwrap();
    assert_eq!(std::fs::read_to_string(info).unwrap(), recovered);
}

#[test]
fn summarize_record_rejects_unparseable_input() {
    assert!(summarize_record(&[0xFF, b'\n']).is_err());
    assert!(summarize_record(b"2026-01-01 no-thread-marker\n").is_err());
    let record = "2026-01-01T00:00:00.000000Z [INFO] thread_id=ThreadId(1) component=\"c\" event=probe detail=\"a b c\" request_id=req-1\n";
    let summary = summarize_record(record.as_bytes()).unwrap();
    assert!(summary.contains("event=probe"), "{summary}");
    assert!(summary.contains("request_id=req-1"), "{summary}");
    assert!(summary.contains("truncated=true"), "{summary}");
    assert!(!summary.contains("detail="), "{summary}");
}

#[test]
fn quoted_atom_and_header_escape_text_boundaries() {
    let mut quoted_text = String::new();
    quoted(&mut Writer::new(&mut quoted_text), "a\"b\\c\nd\te\u{1}f").unwrap();
    assert_eq!(quoted_text, r#""a\"b\\c\nd\te\u{1}f""#);

    let mut bare = String::new();
    atom(&mut Writer::new(&mut bare), "abc-XYZ_09:x.y").unwrap();
    assert_eq!(bare, "abc-XYZ_09:x.y");
    let mut empty = String::new();
    atom(&mut Writer::new(&mut empty), "").unwrap();
    assert_eq!(empty, "\"\"");

    for (level, digit) in [
        (tracing::Level::ERROR, '3'),
        (tracing::Level::WARN, '2'),
        (tracing::Level::INFO, '1'),
        (tracing::Level::DEBUG, '0'),
        (tracing::Level::TRACE, '0'),
    ] {
        let mut text = String::new();
        super::format::header(&mut Writer::new(&mut text), level, "组件", "事件").unwrap();
        assert_eq!(text.chars().next(), Some(digit), "{text}");
        assert!(text.contains("thread_id="), "{text}");
    }
}

#[test]
fn sanitize_helpers_cover_url_and_credential_branches() {
    assert_eq!(safe_endpoint("ftp://user@h/x"), "[invalid_url]");
    assert_eq!(safe_endpoint("http:///path"), "[invalid_url]");
    assert_eq!(
        safe_url("ssh://user@host:22/path?q=1"),
        "ssh://host:22/path"
    );
    assert_eq!(safe_url("h2://host/path"), "[invalid_url]");
    assert_eq!(safe_url("https://host/pa\th"), "[invalid_url]");
    assert_eq!(safe_url("https:///path"), "[invalid_url]");
    assert_eq!(safe_url("https://ho st/path"), "[invalid_url]");
    let long_path = format!("https://host/{}", "a".repeat(4000));
    let truncated = safe_url(&long_path);
    assert!(truncated.len() <= TEXT_LIMIT, "{}", truncated.len());
    assert!(truncated.ends_with("[truncated]"), "{truncated}");

    assert!(!safe_error("password: private-value").contains("private-value"));
    assert!(!safe_error("SK-PROJ-private").contains("private"));
    assert!(!safe_error("longscheme://user@host/path token=still-secret").contains("still-secret"));
    assert_eq!(safe_error("plain diagnostic text"), "plain diagnostic text");
    assert!(sensitive_name("access_token"));
    assert!(sensitive_name("Set-Cookie"));
    assert!(!sensitive_name("username"));
    let rendered = render(&"x".repeat(5000));
    assert!(rendered.len() <= TEXT_LIMIT + 64, "{}", rendered.len());
}

#[test]
fn retention_preserves_non_logs_and_recent_records() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir_all(&directory).unwrap();
    let old = SystemTime::now() - Duration::from_hours(16 * 24);
    for name in [
        "jchtools.log.2026-01-01",
        "jchtools.2026-01-01.123.log",
        "jchtools.log.notes",
        "jchtools.2026-01-01.123.log.backup",
        "jchtools.2026-99-99.123.log",
        "business.log",
    ] {
        let file = std::fs::File::create(directory.join(name)).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
    }
    std::fs::write(directory.join("jchtools.2026-01-02.456.log"), b"recent").unwrap();
    std::fs::create_dir(directory.join("jchtools.log.2026-01-03")).unwrap();
    assert_eq!(
        open_appender(&directory, RetentionWait::Blocking)
            .unwrap()
            .1,
        2
    );
    for name in [
        "jchtools.log.notes",
        "jchtools.2026-01-01.123.log.backup",
        "jchtools.2026-99-99.123.log",
        "business.log",
        "jchtools.2026-01-02.456.log",
        "jchtools.log.2026-01-03",
    ] {
        assert!(directory.join(name).exists(), "不得删除：{name}");
    }
}

/// 覆盖 P-10 / CA-05：每种实际内部入口都具有明确的进程角色。
#[test]
fn internal_process_roles_are_identified() {
    use std::ffi::OsStr;
    for (flag, expected) in [
        ("--meeting-booking-service", "meeting-booking-service"),
        ("--scheduled-tasks-service", "scheduled-tasks-service"),
        ("--system-pressure-service", "system-pressure-service"),
        ("--codeagent-service", "codeagent-service"),
        ("--xberg-broker", "xberg-broker"),
    ] {
        assert_eq!(role_for_mode(Some(OsStr::new(flag))), expected);
    }
    assert_eq!(role_for_mode(None), "gui");
}

/// 覆盖 P-10：实际 CLI 进程不应标成 GUI，CLI 启动的内部代理仍标成代理。
#[test]
fn cli_process_role_uses_executable_identity_and_preserves_broker_mode() {
    use std::ffi::OsStr;
    for name in ["jchocr.exe", "JCHOCR.EXE"] {
        let executable = Some(Path::new(name));
        assert_eq!(role_for_process(executable, None), "jchocr");
        assert_eq!(
            role_for_process(executable, Some(OsStr::new("C:/synthetic-image.png"))),
            "jchocr"
        );
        assert_eq!(
            role_for_process(executable, Some(OsStr::new("--xberg-broker"))),
            "xberg-broker"
        );
    }
    assert_eq!(
        role_for_process(Some(Path::new("JchTools.exe")), None),
        "gui"
    );
    assert_eq!(role_for_process(None, None), "unknown");
}

#[test]
fn background_roles_follow_the_distributed_or_cargo_image_and_exact_modes() {
    use std::ffi::OsStr;

    for image in ["JchTools.Background.exe", "JCHTOOLS-BACKGROUND.EXE"] {
        for (mode, role) in [
            (None, "background"),
            (Some("--service"), "background"),
            (Some("--service--autostart"), "background"),
            (Some("--service--xberg"), "background-temporary"),
            (Some("--maintenance-autostart"), "background-maintenance"),
            (Some("--xberg-broker"), "xberg-broker"),
        ] {
            assert_eq!(
                role_for_process(Some(Path::new(image)), mode.map(OsStr::new)),
                role
            );
        }
    }
    assert_eq!(
        role_for_process(
            Some(Path::new("snap-ocr-worker.exe")),
            Some(OsStr::new("--service"))
        ),
        "unknown"
    );
    assert_eq!(
        role_for_process(
            Some(Path::new("JchTools.exe")),
            Some(OsStr::new("--service--xberg"))
        ),
        "gui"
    );
    assert_eq!(
        role_for_process(
            Some(Path::new("JchTools.exe")),
            Some(OsStr::new("--maintenance-stop"))
        ),
        "desktop-maintenance"
    );
}

#[test]
fn safe_helpers_bound_diagnostic_data() {
    assert_eq!(
        safe_url("https://name:password@example.invalid/a?token=secret#fragment"),
        "https://example.invalid/a"
    );
    assert_eq!(safe_url("not a URL with private data"), "[invalid_url]");
    for text in [
        "password = private-value",
        "token=private-value",
        "Cookie: session=private-value",
        "Bearer private-value",
        "{\"api_key\":\"private-value\"}",
        "sk-private-value",
    ] {
        assert!(!safe_error(text).contains("private-value"));
    }
    let long = "诊".repeat(5000);
    let result = safe_error(&long);
    assert!(result.len() <= TEXT_LIMIT && result.ends_with("[truncated]"));
    assert!(!safe_error("a\nb\rc\0d").chars().any(char::is_control));
    let long_userinfo = format!(
        "https://{}@example.invalid/a?token=private-query",
        "private-credential".repeat(200)
    );
    assert_eq!(safe_url(&long_userinfo), "https://example.invalid/a");
    assert!(!safe_error(&long_userinfo).contains("private-credential"));
    assert_ne!(new_operation_id(), new_operation_id());
}

/// 覆盖 P-10：配置阈值接受大小写和首尾空白，非法值回到 DEBUG。
#[test]
fn log_level_selection_accepts_supported_values_and_defaults() {
    for (input, expected) in [
        (None, LevelFilter::DEBUG),
        (Some(""), LevelFilter::DEBUG),
        (Some(" trace "), LevelFilter::DEBUG),
        (Some(" DeBuG \t"), LevelFilter::DEBUG),
        (Some("INFO"), LevelFilter::INFO),
        (Some(" Warning "), LevelFilter::WARN),
        (Some("error"), LevelFilter::ERROR),
    ] {
        assert_eq!(selected_level(input), expected);
    }
}

/// 覆盖 P-10：即使 PID 被复用，同日历史日志也不能接续写入。
#[test]
fn same_pid_history_is_never_reopened_by_a_new_appender() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir_all(&directory).unwrap();
    let mut timestamp = String::new();
    tracing_subscriber::fmt::time::SystemTime
        .format_time(&mut Writer::new(&mut timestamp))
        .unwrap();
    let date = &timestamp[..10];
    let pid = std::process::id();
    let history = [
        directory.join(format!("jchtools.{date}.{pid}.log")),
        directory.join(format!("jchtools.{date}.{pid}-1-1.log")),
    ];
    for path in &history {
        std::fs::write(path, b"previous-process-record\n").unwrap();
    }
    let (mut appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let record = info_record("new-process-record", 0);
    appender.append(1, record.as_bytes()).unwrap();
    for path in &history {
        assert_eq!(std::fs::read(path).unwrap(), b"previous-process-record\n");
    }
    assert_eq!(
        std::fs::read_to_string(directory.join("info.log")).unwrap(),
        record
    );
}

fn info_record(event: &str, size: usize) -> String {
    let mut text = String::new();
    super::format::header(
        &mut Writer::new(&mut text),
        tracing::Level::INFO,
        "测试",
        event,
    )
    .unwrap();
    text.remove(0);
    if size != 0 {
        let padding = size - text.len() - 25;
        text.push_str(&"诊".repeat(padding / 3));
        text.push_str(&"a".repeat(padding % 3));
    }
    super::format::finish_record(&mut Writer::new(&mut text)).unwrap();
    text
}

/// P-10：沿用历史用例名；重启复用分级文件，旧版分段不再续写。
#[test]
fn reinitialized_appenders_never_share_existing_files() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (mut first, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let one = info_record("first", 0);
    let two = info_record("second", 0);
    first.append(1, one.as_bytes()).unwrap();
    let (mut second, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    second.append(1, two.as_bytes()).unwrap();
    first.append(1, one.as_bytes()).unwrap();
    assert_eq!(
        std::fs::read_to_string(directory.join("info.log")).unwrap(),
        format!("{one}{two}{one}")
    );
    assert_eq!(directory.read_dir().unwrap().count(), 4);
}

/// P-10：满额文件在实例重启后仍串行淘汰并保留先后顺序（进程内双实例等价路径）。
#[test]
fn sequential_instances_roll_over_full_file_in_order() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("info.log");
    let record = info_record("history", RECORD_LIMIT);
    std::fs::write(&path, record.repeat(FILE_LIMIT as usize / RECORD_LIMIT)).unwrap();
    {
        let (mut appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
        for sequence in 0..32_u64 {
            let probe = info_record("parallel_probe", 0)
                .replace(" run_id=", &format!(" sequence={sequence} run_id="));
            appender.append(1, probe.as_bytes()).unwrap();
        }
    }
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.len() <= FILE_LIMIT as usize);
    assert!(saved.starts_with(&record), "淘汰后仍保留最近的历史记录");
    let mut positions = Vec::new();
    for sequence in 0..32_u64 {
        let marker = format!("event=parallel_probe sequence={sequence} ");
        positions.push(
            saved
                .find(&marker)
                .unwrap_or_else(|| panic!("缺少 {marker}")),
        );
    }
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "序列必须按写入顺序保留"
    );
    assert_eq!(directory.read_dir().unwrap().count(), 4);
}

/// P-10：按记录时间清理，即使文件今天仍有写入，也不保留过期行。
#[test]
fn dated_records_expire_without_splitting_at_midnight() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("info.log");
    let mut expired = info_record("expired", 0);
    expired.replace_range(..10, "2000-01-01");
    let mut yesterday = info_record("previous_day", 0);
    yesterday.replace_range(
        ..10,
        &(time::OffsetDateTime::now_utc() - Duration::from_secs(86400))
            .date()
            .to_string(),
    );
    let recent = info_record("recent", 0);
    std::fs::write(&path, format!("{expired}{yesterday}{recent}")).unwrap();
    drop(open_appender(&directory, RetentionWait::Blocking).unwrap());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{yesterday}{recent}")
    );
    assert_eq!(directory.read_dir().unwrap().count(), 4);
}

#[test]
fn retention_removes_late_expired_records_between_recent_events() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("info.log");
    let first = info_record("first", 0);
    let last = info_record("last", 0);
    let mut expired = info_record("expired", 0);
    expired.replace_range(..10, "2000-01-01");
    std::fs::write(&path, format!("{first}{expired}{last}{expired}")).unwrap();
    let (mut appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{first}{last}")
    );

    let queued = info_record("queued", 0);
    appender
        .append(1, format!("{expired}{queued}{expired}").as_bytes())
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{first}{last}{queued}")
    );
}

#[test]
fn overflow_evicts_oldest_events_even_when_written_last() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (mut first, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let (mut second, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let recent = info_record("recent", RECORD_LIMIT);
    let mut delayed = info_record("delayed", RECORD_LIMIT);
    delayed.replace_range(
        ..10,
        &(time::OffsetDateTime::now_utc() - Duration::from_hours(48))
            .date()
            .to_string(),
    );
    let count = FILE_LIMIT as usize / RECORD_LIMIT;
    for _ in 0..count * 3 / 4 {
        first.append(1, recent.as_bytes()).unwrap();
    }
    for _ in 0..count / 4 {
        second.append(1, delayed.as_bytes()).unwrap();
    }
    let incoming = info_record("incoming", 0);
    first.append(1, incoming.as_bytes()).unwrap();
    let saved = std::fs::read_to_string(directory.join("info.log")).unwrap();
    assert!(saved.len() <= FILE_LIMIT as usize);
    let history = saved.strip_suffix(&incoming).unwrap();
    assert!(history.starts_with(&recent));
    assert_eq!(history.matches(&recent).count(), count * 3 / 4);
    assert!(history
        .lines()
        .all(|line| line.ends_with(&recent[recent.len() - 25..recent.len() - 1])));
}

#[test]
fn inconsistent_history_tail_is_not_overwritten() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (mut appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let existing = directory.join("info.log");
    let valid = info_record("existing", 0);
    let truncated = valid.trim_end_matches('\n');
    std::fs::write(&existing, truncated).unwrap();
    assert!(appender
        .append(1, info_record("new", 0).as_bytes())
        .is_err());
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), truncated);
}

#[test]
fn gui_writer_retries_unwritten_levels_once_lock_is_available() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (appender, _) = open_appender(&directory, RetentionWait::Bounded).unwrap();
    let mut writer = ObservedWriter::new(appender);
    let first = info_record("before-contention", 0);
    let other = info_record("during-contention", 0).replacen(" [INFO]", " [ERROR]", 1);
    writer
        .write_all(format!("1{first}3{other}").as_bytes())
        .unwrap();
    let lock = std::fs::File::create(directory.with_extension("retention.lock")).unwrap();
    lock.lock().unwrap();
    assert_eq!(writer.flush().unwrap_err().kind(), io::ErrorKind::TimedOut);
    lock.unlock().unwrap();
    let last = info_record("after-contention", 0);
    writer.write_all(format!("1{last}").as_bytes()).unwrap();
    writer.flush().unwrap();
    writer.flush().unwrap();
    assert_eq!(
        std::fs::read_to_string(directory.join("info.log")).unwrap(),
        format!("{first}{last}")
    );
    assert_eq!(
        std::fs::read_to_string(directory.join("error.log")).unwrap(),
        other
    );
}

#[test]
fn gui_writer_keeps_full_batch_and_next_record_until_final_flush() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (appender, _) = open_appender(&directory, RetentionWait::Bounded).unwrap();
    let mut writer = ObservedWriter::new(appender);
    let first = info_record("full", RECORD_LIMIT);
    let second = info_record("next", 0);
    let lock = std::fs::File::create(directory.with_extension("retention.lock")).unwrap();
    lock.lock().unwrap();
    writer
        .write_all(format!("1{first}1{second}").as_bytes())
        .unwrap();
    lock.unlock().unwrap();
    drop(writer);
    assert_eq!(
        std::fs::read_to_string(directory.join("info.log")).unwrap(),
        format!("{first}{second}")
    );
}

#[test]
fn gui_writer_rejects_overflow_without_evicting_accepted_records() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (appender, _) = open_appender(&directory, RetentionWait::Bounded).unwrap();
    let mut writer = ObservedWriter::new(appender);
    let first = info_record("first", RECORD_LIMIT);
    let second = info_record("second", RECORD_LIMIT);
    let lock = std::fs::File::create(directory.with_extension("retention.lock")).unwrap();
    lock.lock().unwrap();
    writer
        .write_all(format!("1{first}1{second}").as_bytes())
        .unwrap();
    assert!(writer
        .write_all(format!("1{}", info_record("overflow", 0)).as_bytes())
        .is_err());
    lock.unlock().unwrap();
    writer.flush().unwrap();
    assert_eq!(
        std::fs::read_to_string(directory.join("info.log")).unwrap(),
        format!("{first}{second}")
    );
}

#[test]
fn diagnostic_writer_flushes_full_batches_without_losing_records() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let mut writer = ObservedWriter::new(appender);
    let first = info_record("full", RECORD_LIMIT);
    let second = info_record("new", 0);
    writer
        .write_all(format!("1{first}1{second}").as_bytes())
        .unwrap();
    let path = directory.join("info.log");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        first,
        "满批必须先保存"
    );
    writer.flush().unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{first}{second}")
    );
}

/// 同名文件被其他程序占用时不能覆盖或追加。
#[test]
fn rotation_skips_files_reserved_by_other_writers() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (mut appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let occupied = directory.join("info.log");
    std::fs::write(&occupied, b"other-writer-record\n").unwrap();
    assert!(appender
        .append(1, info_record("new", 0).as_bytes())
        .is_err());
    assert!(open_appender(&directory, RetentionWait::Blocking).is_err());
    assert_eq!(std::fs::read(&occupied).unwrap(), b"other-writer-record\n");
}

/// 覆盖 P-10：新旧精确归属均参与保留期，近似名称与未知文件不受影响。
#[test]
fn retention_recognizes_exact_process_run_names_only() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir_all(&directory).unwrap();
    let owned = [
        "jchtools.log.2026-01-01",
        "jchtools.2026-01-01.123.log",
        "jchtools.2026-01-01.123.4.log",
        "jchtools.2026-01-01.123-456-7.log",
        "jchtools.2026-01-01.123-456-7.8.log",
    ];
    let unknown = [
        "jchtools.2026-01-01.123-456.log",
        "jchtools.2026-01-01.123-456-7-8.log",
        "jchtools.2026-01-01.123--7.log",
        "jchtools.2026-01-01.123-456-sequence.log",
        "jchtools.2026-01-01.123-456-7..log",
        "jchtools.2026-01-01.123-456-7.8.9.log",
        "jchtools.2026-99-01.123-456-7.log",
        "jchtools.2026-01-01.123-456-7.log.backup",
        "business.log",
    ];
    let old = SystemTime::now() - Duration::from_hours(16 * 24);
    for name in owned.iter().chain(&unknown) {
        let file = std::fs::File::create(directory.join(name)).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
    }
    assert_eq!(
        open_appender(&directory, RetentionWait::Blocking)
            .unwrap()
            .1,
        owned.len() as u64
    );
    for name in owned {
        assert!(!directory.join(name).exists(), "应清理过期日志：{name}");
    }
    for name in unknown {
        assert!(directory.join(name).exists(), "不得删除未知文件：{name}");
    }
}

/// 覆盖 P-10：UTF-8 和 LF 均计入容量；淘汰按同一顺序且保留未知文件。
#[test]
fn bounded_sink_rotates_before_overflow_and_limits_owned_history() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (mut appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let unowned = directory.join("jchtools.2026-01-01.123.log.gz");
    std::fs::write(&unowned, b"unowned compressed history").unwrap();
    let record = info_record("retained", RECORD_LIMIT);
    assert_eq!(record.len(), RECORD_LIMIT);
    let path = directory.join("info.log");
    let final_record = info_record("final-observable-record", 0);
    for excess in [0, 1] {
        std::fs::write(&path, []).unwrap();
        for _ in 1..FILE_LIMIT / RECORD_LIMIT as u64 {
            appender.append(1, record.as_bytes()).unwrap();
        }
        let fill = info_record("fill", RECORD_LIMIT - final_record.len() + excess);
        appender.append(1, fill.as_bytes()).unwrap();
        appender.append(1, final_record.as_bytes()).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved.len() == FILE_LIMIT as usize, excess == 0);
        assert!(saved.len() <= FILE_LIMIT as usize);
        assert!(saved.starts_with(&record) && saved.ends_with(&final_record));
        assert!(saved
            .lines()
            .all(|line| line.ends_with(&format!("run_id={:016x}", diagnostic_run_id()))));
    }
    assert_eq!(directory.read_dir().unwrap().count(), 5);
    assert_eq!(
        std::fs::read(&unowned).unwrap(),
        b"unowned compressed history"
    );
}

/// 覆盖 P-10：超大单条事件保留身份、去敏诊断字段及截断标记，不拆成多行。
#[test]
fn oversized_record_preserves_identity_and_error_metadata() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    let (appender, _) = open_appender(&directory, RetentionWait::Blocking).unwrap();
    let mut writer = ObservedWriter::new(appender);
    let date = time::OffsetDateTime::now_utc().date();
    let record = format!(
        "3{date}T00:00:00.000000Z [截图服务] [ERROR] thread_id=ThreadId(1) component=\"安全组件\" event=oversized_failure span_id=1 span=\"outer\" stage=\"外层阶段\" error_type=OuterContext error_code=1 elapsed_ms=999 detail=\"{}\" stage=\"连接失败\" error_type=ConnectionRefused error_code=10061 elapsed_ms=7 request_id=probe-id\n",
        "诊断\\\"".repeat(RECORD_LIMIT)
    );
    writer
        .write_all(summarize_record(record.as_bytes()).unwrap().as_bytes())
        .unwrap();
    writer.flush().unwrap();
    let captured = std::fs::read_to_string(directory.join("error.log")).unwrap();
    assert!(captured.starts_with(&format!("{date}T00:00:00.000000Z [截图服务] [ERROR]")));
    assert!(captured.ends_with(&format!("run_id={:016x}\n", diagnostic_run_id())));
    assert_eq!(captured.lines().count(), 1);
    assert!(captured.len() <= RECORD_LIMIT);
    for field in [
        "event=oversized_failure",
        "component=\"安全组件\"",
        "stage=\"连接失败\"",
        "error_type=ConnectionRefused",
        "error_code=10061",
        "elapsed_ms=7",
        "request_id=probe-id",
        "truncated=true",
    ] {
        assert!(captured.contains(field), "缺少诊断字段：{field}");
    }
    assert!(!captured.contains("detail="));
}

/// 覆盖 P-10：已有超大日志不截断、不删除，也不借数量清理迁移。
#[test]
fn oversized_existing_history_blocks_without_destructive_migration() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir_all(&directory).unwrap();
    let existing = directory.join("jchtools.2026-01-01.123.log");
    std::fs::File::create(&existing)
        .unwrap()
        .set_len(FILE_LIMIT + 1)
        .unwrap();
    assert!(open_appender(&directory, RetentionWait::Blocking).is_err());
    assert_eq!(std::fs::metadata(existing).unwrap().len(), FILE_LIMIT + 1);
}

#[test]
fn endpoint_log_omits_credentials_and_signed_path() {
    assert_eq!(
        safe_endpoint("https://user:pass@example.test/private-token?q=secret"),
        "https://example.test"
    );
    assert_eq!(safe_endpoint("invalid private value"), "[invalid_url]");
    assert_eq!(safe_endpoint("socks5://[::1]:1080"), "socks5://[::1]:1080");
}

#[test]
fn open_level_rejects_directory_and_hardlinked_log_files() {
    let temp = workspace();
    let directory = temp.path().join(LOG_DIR);
    std::fs::create_dir_all(directory.join("info.log")).unwrap();
    assert!(open_appender(&directory, RetentionWait::Blocking).is_err());

    let linked_temp = workspace();
    let linked_directory = linked_temp.path().join(LOG_DIR);
    let (mut appender, _) = open_appender(&linked_directory, RetentionWait::Blocking).unwrap();
    let record = info_record("linked-history", 0);
    appender.append(1, record.as_bytes()).unwrap();
    std::fs::hard_link(
        linked_directory.join("info.log"),
        linked_directory.join("info-alias.log"),
    )
    .unwrap();
    assert!(
        appender.append(1, record.as_bytes()).is_err(),
        "已有其他硬链接的日志文件不得追加"
    );
}

#[test]
fn product_log_name_boundaries() {
    use super::appender::product_log_name;
    assert!(product_log_name("jchtools.log.2026-01-01"));
    assert!(product_log_name("jchtools.2026-02-29.123-456-7.8.log"));
    assert!(!product_log_name("jchtools.log.2026-13-01"));
    assert!(!product_log_name("jchtools.log.2026-01-32"));
    assert!(!product_log_name("jchtools.log.2026-1-01"));
    assert!(!product_log_name("jchtools.2026-01-01.123-456.log"));
    assert!(!product_log_name("jchtools.log.20260101"));
    assert!(!product_log_name("other.log.2026-01-01"));
}
