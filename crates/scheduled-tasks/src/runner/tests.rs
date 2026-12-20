#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::storage::{self, Start, TestStateRoot};
use crate::{IntervalUnit, Task};
use std::collections::BTreeMap;
use std::io::{Cursor, ErrorKind, Read};
use std::path::Path;

fn dummy_task(dir: &Path, shell: &str, command: &str) -> Task {
    Task {
        id: 0,
        name: "测试任务".into(),
        command: command.into(),
        working_directory: dir.to_string_lossy().into_owned(),
        interval: 1,
        unit: IntervalUnit::Minutes,
        enabled: true,
        shell: shell.into(),
        environment: BTreeMap::new(),
        timeout_seconds: None,
    }
}

fn fabricated_start(task: Task, run_id: i64) -> Start {
    Start {
        task,
        run_id,
        started: storage::now(),
        prepare_directory: false,
        #[cfg(windows)]
        merge_eligible: false,
        #[cfg(windows)]
        adopted: false,
    }
}

fn output_with(stdout: &[u8], stderr: &[u8]) -> (Output, Arc<Mutex<Tail>>) {
    let tail = Arc::new(Mutex::new(Tail::default()));
    {
        let mut guard = tail.lock().unwrap();
        if !stdout.is_empty() {
            guard.append(false, stdout);
        }
        if !stderr.is_empty() {
            guard.append(true, stderr);
        }
    }
    let failed = Arc::new(AtomicBool::new(false));
    (
        Output {
            tail: Arc::clone(&tail),
            failed,
        },
        tail,
    )
}

#[test]
fn tail_separates_channels_and_merges_small_chunks() {
    let mut tail = Tail::default();
    tail.append(false, b"hello ");
    tail.append(false, b"world");
    tail.append(true, b"oops");
    tail.append(false, b"!");
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    tail.snapshot(&mut stdout, &mut stderr);
    assert_eq!(stdout, b"hello world!");
    assert_eq!(stderr, b"oops");
    assert_eq!(tail.version, 4);
    assert!(!tail.truncated);

    let mut big = Tail::default();
    big.append(false, &vec![b'a'; 8192]);
    big.append(false, b"b");
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    big.snapshot(&mut stdout, &mut stderr);
    assert_eq!(stdout.len(), 8193);
    assert_eq!(*stdout.last().unwrap(), b'b');
    assert!(stderr.is_empty());
}

#[test]
fn tail_truncates_to_limit_keeping_newest_bytes() {
    let mut tail = Tail::default();
    tail.append(false, &vec![b'a'; 10]);
    tail.append(false, &vec![b'b'; LOG_LIMIT - 10]);
    tail.append(false, b"c");
    assert!(tail.truncated);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    tail.snapshot(&mut stdout, &mut stderr);
    assert_eq!(stdout.len(), LOG_LIMIT);
    assert_eq!(&stdout[..9], &[b'a'; 9], "最旧的一字节被淘汰");
    assert_eq!(stdout[9], b'b');
    assert_eq!(*stdout.last().unwrap(), b'c');

    let mut evict = Tail::default();
    for (channel, old) in [
        (false, b"old stdout"),
        (true, b"old stderr"),
        (false, b"more stale"),
        (true, b"stale last"),
    ] {
        evict.append(channel, old);
    }
    evict.append(true, &vec![b'e'; LOG_LIMIT]);
    evict.append(false, b"last");
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    evict.snapshot(&mut stdout, &mut stderr);
    assert_eq!(stdout, b"last", "交错淘汰后仅保留新到达的标准输出");
    assert_eq!(stderr.len(), LOG_LIMIT - 4);
    assert!(
        stderr.iter().all(|byte| *byte == b'e'),
        "保留的新尾部不能混入过期片段"
    );
    assert!(evict.truncated);
}

struct FailReader;
impl Read for FailReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from(ErrorKind::Other))
    }
}

struct FlakyReader {
    interrupted: bool,
    sent: bool,
}
impl Read for FlakyReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.interrupted {
            self.interrupted = true;
            return Err(std::io::Error::from(ErrorKind::Interrupted));
        }
        if !self.sent {
            self.sent = true;
            buf[..3].copy_from_slice(b"abc");
            return Ok(3);
        }
        Ok(0)
    }
}

#[test]
fn capture_reads_to_eof_tolerates_interrupt_and_flags_failure() {
    let tail = Arc::new(Mutex::new(Tail::default()));
    let failed = Arc::new(AtomicBool::new(false));
    capture(
        Cursor::new(b"payload".to_vec()),
        false,
        1,
        Arc::clone(&tail),
        Arc::clone(&failed),
    )
    .join()
    .unwrap();
    assert!(!failed.load(Ordering::Relaxed));
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    tail.lock().unwrap().snapshot(&mut stdout, &mut stderr);
    assert_eq!(stdout, b"payload");
    assert!(stderr.is_empty());

    let tail = Arc::new(Mutex::new(Tail::default()));
    let failed = Arc::new(AtomicBool::new(false));
    capture(
        FlakyReader {
            interrupted: false,
            sent: false,
        },
        true,
        2,
        Arc::clone(&tail),
        Arc::clone(&failed),
    )
    .join()
    .unwrap();
    assert!(!failed.load(Ordering::Relaxed), "中断可重试，不算失败");
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    tail.lock().unwrap().snapshot(&mut stdout, &mut stderr);
    assert_eq!(stderr, b"abc");

    let failed = Arc::new(AtomicBool::new(false));
    capture(
        FailReader,
        false,
        3,
        Arc::new(Mutex::new(Tail::default())),
        Arc::clone(&failed),
    )
    .join()
    .unwrap();
    assert!(failed.load(Ordering::Relaxed));
}

#[test]
fn command_builds_cmd_and_powershell_without_spawning() {
    let root = TestStateRoot::new();
    let work = root.path().join("work");
    let mut task = dummy_task(&work, "cmd.exe", "echo ok");
    let command = command(&task, true).unwrap();
    assert!(work.is_dir(), "prepare_directory 创建工作目录");
    assert!(command.get_program().to_string_lossy().ends_with("cmd.exe"));
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(args.contains(&"/D".to_string()));
    assert!(args.contains(&"/S".to_string()));
    assert!(args.contains(&"/C".to_string()));
    assert!(args.iter().any(|arg| arg.contains("echo ok")));
    assert_eq!(command.get_current_dir(), Some(work.as_path()));
    let prepared: Vec<_> = command.get_envs().collect();
    assert!(prepared.iter().any(|(key, value)| {
        key.to_string_lossy() == "NoDefaultCurrentDirectoryInExePath"
            && value.is_some_and(|value| value.to_string_lossy() == "1")
    }));

    task.shell = "powershell.exe".into();
    task.command = "Write-Output ok".into();
    let command = super::command(&task, false).unwrap();
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(args.contains(&"-NoLogo".to_string()));
    assert!(args.contains(&"-NonInteractive".to_string()));
    assert!(args
        .iter()
        .any(|arg| arg.contains("[Console]::OutputEncoding")));
    assert!(args.iter().any(|arg| arg.contains("Write-Output ok")));

    // 用户环境变量原样带入；固定命令但有自定义环境时不走安全 PATH 查找。
    task.environment.insert("FOO".into(), "bar".into());
    let command = super::command(&task, false).unwrap();
    assert!(command.get_envs().any(|(key, value)| {
        key.to_string_lossy() == "FOO"
            && value.is_some_and(|value| value.to_string_lossy() == "bar")
    }));

    task.working_directory = String::new();
    let command = super::command(&task, false).unwrap();
    assert_eq!(command.get_current_dir(), None);
}

#[test]
fn command_fixed_refresh_uses_system_cmd_only_for_safe_lookup() {
    let root = TestStateRoot::new();
    let mut task = dummy_task(root.path(), "cmd.exe", storage::REFRESH_COMMAND);
    #[cfg(windows)]
    {
        let command = command(&task, true).unwrap();
        assert_eq!(
            std::path::Path::new(command.get_program()),
            super::system_cmd().unwrap().as_path()
        );
        assert!(
            command
                .get_envs()
                .any(|(key, _)| key.to_string_lossy() == "PATH"),
            "安全查找带入仅绝对目录的 PATH"
        );
        task.environment.insert("X".into(), "1".into());
        let command = super::command(&task, true).unwrap();
        assert_eq!(
            command.get_program(),
            "cmd.exe",
            "有自定义环境时不走安全查找"
        );
    }
    #[cfg(not(windows))]
    {
        let command = command(&task, true).unwrap();
        assert_eq!(command.get_program(), "cmd.exe");
    }
    let _ = &mut task;
}

#[test]
fn command_prepare_directory_failure_is_typed_error() {
    let root = TestStateRoot::new();
    let file = root.path().join("blocker");
    std::fs::write(&file, b"x").unwrap();
    let task = dummy_task(&file.join("child"), "cmd.exe", "echo ok");
    match command(&task, true) {
        Err(error) => assert_eq!(error, "directory"),
        Ok(_) => panic!("工作目录不可创建必须失败"),
    }
    assert!(command(&task, false).is_ok(), "不准备目录时不访问该路径");
}

#[test]
fn history_flush_persists_tail_and_tolerates_missing_writer() {
    let root = TestStateRoot::new();
    let task = dummy_task(root.path(), "cmd.exe", "echo ok");
    let id = storage::save(&task).unwrap();
    storage::request_run(id).unwrap();
    let starts = storage::poll(|| None).unwrap();
    let start = starts.into_iter().next().unwrap();
    let (output, tail) = output_with(b"first", b"err1");
    let mut history = History::new(start);
    history.flush(&output);
    let log = storage::Observer::open()
        .unwrap()
        .read_log(history.start.run_id)
        .unwrap();
    assert_eq!(log.stdout, "first");
    assert_eq!(log.stderr, "err1");
    history.flush(&output);
    tail.lock().unwrap().append(false, b" second");
    history.flush(&output);
    let log = storage::Observer::open()
        .unwrap()
        .read_log(history.start.run_id)
        .unwrap();
    assert_eq!(log.stdout, "first second");

    // 日志目录不可创建时 writer 为空，flush 直接返回而不 panic。
    let blocked = storage::data_dir().unwrap().join("scheduled-tasks-logs");
    std::fs::remove_dir_all(&blocked).unwrap();
    std::fs::write(&blocked, b"file not dir").unwrap();
    let orphan = fabricated_start(dummy_task(root.path(), "cmd.exe", "echo ok"), 888_888);
    let mut history = History::new(orphan);
    assert!(history.writer.is_none());
    history.flush(&output);
}

#[test]
fn completion_unstarted_and_save_persist_outcomes() {
    let root = TestStateRoot::new();
    let task = dummy_task(root.path(), "cmd.exe", "echo ok");
    let id = storage::save(&task).unwrap();
    storage::request_run(id).unwrap();
    let starts = storage::poll(|| None).unwrap();
    let start = starts.into_iter().next().unwrap();
    let completion = Completion::unstarted(&start, "成功");
    assert_eq!(completion.task_id, id);
    assert_eq!(completion.run_id, start.run_id);
    assert_eq!(completion.outcome, "成功");
    assert_eq!(completion.code, None);
    completion.save();
    let history = storage::Observer::open().unwrap().history(id).unwrap();
    assert_eq!(history[0].status, "成功");
    assert!(!storage::Observer::open().unwrap().list().unwrap().tasks[0].running);

    // 其余固定结果文案走同一保存路径（记录不存在时更新 0 行仍成功返回）。
    for (index, outcome) in ["超时", "已停止", "失败"].iter().enumerate() {
        let fake = fabricated_start(task.clone(), 700_000 + index as i64);
        Completion::unstarted(&fake, outcome).save();
    }
}

#[test]
fn execute_with_shutdown_preset_saves_stopped_without_launching() {
    let root = TestStateRoot::new();
    let task = dummy_task(root.path(), "cmd.exe", "echo ok");
    let id = storage::save(&task).unwrap();
    storage::request_run(id).unwrap();
    let starts = storage::poll(|| None).unwrap();
    let start = starts.into_iter().next().unwrap();
    let shutdown = AtomicBool::new(true);
    execute(start, &shutdown);
    let history = storage::Observer::open().unwrap().history(id).unwrap();
    assert_eq!(history[0].status, "已停止");
}

#[test]
fn completion_retries_rejected_storage_write_without_regressing_run_state() {
    let root = TestStateRoot::new();
    let id = crate::save(&dummy_task(root.path(), "cmd.exe", "echo ok")).unwrap();
    crate::run_now(id).unwrap();
    let start = storage::poll(|| None).unwrap().pop().unwrap();
    let db = storage::open().unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_result BEFORE UPDATE OF ended ON runs \
         BEGIN SELECT RAISE(ABORT, 'fixture: temporarily unavailable'); END;",
    )
    .unwrap();
    let mut attempts = 0;
    let completion = Completion::unstarted(&start, "失败");
    let traces = crate::trace_fixture::events(|| {
        completion.save_with_delay(|_| {
            attempts += 1;
            if attempts == 20 {
                assert_eq!(crate::history(id).unwrap()[0].status, "运行中");
            }
        })
    });
    let failure = traces
        .iter()
        .find(|event| event.get("event") == Some("scheduled_run_finish_failed"))
        .unwrap();
    assert_eq!(
        failure.get("run_id"),
        Some(start.run_id.to_string().as_str())
    );
    assert!(
        failure.get("elapsed_ms").is_some(),
        "持久化失败能按执行编号和耗时诊断"
    );
    assert_eq!(attempts, 20, "持久失败要有重试上限");
    let mut retries = 0;
    completion.save_with_delay(|_| {
        retries += 1;
        db.execute_batch("DROP TRIGGER refuse_result").unwrap();
    });
    assert_eq!(retries, 1);
    assert_eq!(crate::history(id).unwrap()[0].status, "失败");
    assert!(!crate::list().unwrap().tasks[0].running);
}

#[test]
fn refused_truncation_bit_marks_capture_failed_instead_of_silently_reporting_success() {
    let root = TestStateRoot::new();
    let id = crate::save(&dummy_task(root.path(), "cmd.exe", "echo ok")).unwrap();
    crate::run_now(id).unwrap();
    let start = storage::poll(|| None).unwrap().pop().unwrap();
    let db = storage::open().unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_truncate BEFORE UPDATE OF truncated ON runs \
         BEGIN SELECT RAISE(ABORT, 'fixture: cannot save truncation'); END;",
    )
    .unwrap();
    let mut history = History::new(start);
    let (output, tail) = output_with(b"first", b"");
    let bytes = vec![b'x'; LOG_LIMIT];
    tail.lock().unwrap().append(false, &bytes);
    history.flush(&output);
    assert!(output.failed.load(Ordering::Relaxed));
    assert!(
        !crate::read_log(history.start.run_id)
            .unwrap()
            .record
            .truncated
    );
    db.execute_batch("DROP TRIGGER refuse_truncate").unwrap();
    history.flush(&output);
    let recovered = crate::read_log(history.start.run_id).unwrap();
    assert!(recovered.record.truncated);
    assert_eq!(recovered.stdout.as_bytes(), &bytes);
}

#[cfg(windows)]
pub(crate) mod simulated {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::os::windows::process::ExitStatusExt;
    use std::rc::Rc;

    #[derive(Default)]
    pub(crate) struct ChildState {
        pub(crate) exit: Cell<Option<u32>>,
        pub(crate) descendants: Cell<u32>,
        pub(crate) killed: Cell<bool>,
        pub(crate) closed: Cell<bool>,
        wait_fails: Cell<bool>,
        query_fails: Cell<bool>,
        missing_output: bool,
        attach_fails: bool,
        terminate_fails: bool,
        capture_panics: bool,
        polls_before_exit: Cell<u32>,
    }

    impl ChildState {
        pub(crate) fn fail_wait(&self) {
            self.wait_fails.set(true);
        }
    }

    pub(crate) struct FakeChild(Rc<ChildState>);

    thread_local! {
        static CHILDREN: RefCell<VecDeque<Rc<ChildState>>> = const { RefCell::new(VecDeque::new()) };
    }

    pub(crate) fn spawn_next(state: ChildState) -> Rc<ChildState> {
        let child = Rc::new(state);
        CHILDREN.with_borrow_mut(|queue| queue.push_back(Rc::clone(&child)));
        child
    }

    pub(crate) struct Captured {
        bytes: Cursor<&'static [u8]>,
        panics: bool,
    }

    impl Read for Captured {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(!self.panics, "injected capture reader panic");
            self.bytes.read(buf)
        }
    }

    impl Process for FakeChild {
        type Stdout = Captured;
        type Stderr = Cursor<&'static [u8]>;

        fn spawn(_: &mut Command) -> Result<Self, Option<std::io::Error>> {
            CHILDREN
                .with_borrow_mut(|queue| queue.pop_front())
                .map(Self)
                .ok_or_else(|| Some(ErrorKind::NotFound.into()))
        }

        fn attach(&mut self) -> Result<(), Option<std::io::Error>> {
            if self.0.attach_fails {
                self.0.killed.set(true);
                return Err(Some(ErrorKind::PermissionDenied.into()));
            }
            Ok(())
        }

        fn id(&self) -> u32 {
            17
        }

        fn take_output(&mut self) -> (Option<Self::Stdout>, Option<Self::Stderr>) {
            let stdout = (!self.0.missing_output).then(|| Captured {
                bytes: Cursor::new(b"stdout\n".as_slice()),
                panics: self.0.capture_panics,
            });
            (stdout, Some(Cursor::new(b"stderr\n".as_slice())))
        }

        fn kill(&mut self) -> std::io::Result<()> {
            self.0.killed.set(true);
            Ok(())
        }

        fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
            if self.0.wait_fails.get() {
                return Err(ErrorKind::NotFound.into());
            }
            if let Some(left) = self.0.polls_before_exit.get().checked_sub(1) {
                self.0.polls_before_exit.set(left);
                return Ok(None);
            }
            Ok(self.0.exit.get().map(ExitStatus::from_raw))
        }

        fn wait(&mut self) -> std::io::Result<ExitStatus> {
            Ok(ExitStatus::from_raw(self.0.exit.get().unwrap_or(1)))
        }

        fn active_processes(&self) -> std::io::Result<u32> {
            if self.0.query_fails.get() {
                return Err(ErrorKind::PermissionDenied.into());
            }
            let active = self.0.descendants.get();
            if self.0.killed.get() {
                self.0.descendants.set(active.saturating_sub(1));
            }
            Ok(active)
        }

        fn terminate(&self) -> std::io::Result<()> {
            if self.0.terminate_fails {
                return Err(ErrorKind::PermissionDenied.into());
            }
            self.0.killed.set(true);
            Ok(())
        }

        fn close_job(&mut self) {
            self.0.closed.set(true);
        }
    }

    fn claimed(root: &TestStateRoot, seconds: Option<u64>) -> Start {
        let mut task = dummy_task(root.path(), "cmd.exe", "echo ok");
        task.timeout_seconds = seconds;
        let id = crate::save(&task).unwrap();
        crate::run_now(id).unwrap();
        storage::poll(|| None).unwrap().pop().unwrap()
    }

    #[test]
    fn execution_waits_for_descendants_then_persists_exit_and_final_output() {
        let root = TestStateRoot::new();
        let start = claimed(&root, None);
        let (id, run_id) = (start.task.id, start.run_id);
        let state = spawn_next(ChildState {
            exit: Cell::new(Some(0)),
            descendants: Cell::new(1),
            ..ChildState::default()
        });
        let mut execution = Execution::<FakeChild>::scheduled(start).ok().unwrap();
        assert_eq!(execution.task_id(), Some(id));
        assert_eq!(execution.task_name(), Some("测试任务"));
        assert_eq!(execution.poll(false), None, "主进程退出时仍等待整个 Job");
        state.descendants.set(0);
        let result = execution.poll(false).unwrap();
        let (ok, completion) = execution.finish(result);
        assert!(ok);
        completion.unwrap().save();
        let log = crate::read_log(run_id).unwrap();
        assert_eq!(log.stdout, "stdout\n");
        assert_eq!(log.stderr, "stderr\n");
        assert_eq!(log.record.exit_code, Some(0));
        assert_eq!(log.record.status, "成功");
        assert!(!state.killed.get(), "自然退出不应发送终止请求");
    }

    #[test]
    fn execution_records_stops_timeouts_and_failed_kernel_queries() {
        let root = TestStateRoot::new();
        for (action, expected, kill_fails) in [
            ("manual", "已停止", false),
            ("deadline", "超时", false),
            ("wait", "失败", true),
            ("job", "失败", false),
            ("shutdown", "已停止", false),
        ] {
            let start = claimed(&root, Some(60));
            let id = start.task.id;
            let state = spawn_next(ChildState {
                terminate_fails: kill_fails,
                descendants: Cell::new(1),
                ..ChildState::default()
            });
            let mut execution = Execution::<FakeChild>::scheduled(start).ok().unwrap();
            execution.history.as_mut().unwrap().last_flush -= Duration::from_secs(1);
            assert_eq!(execution.poll(false), None);
            match action {
                "manual" => crate::stop_run(id).unwrap(),
                "deadline" => execution.began -= Duration::from_secs(61),
                "wait" => state.wait_fails.set(true),
                "job" => state.query_fails.set(true),
                _ => {}
            }
            let outcome = execution.poll(action == "shutdown").unwrap();
            let (success, completion) = execution.finish(outcome);
            assert!(!success);
            completion.unwrap().save();
            assert_eq!(crate::history(id).unwrap()[0].status, expected);
            assert_eq!(state.closed.get(), kill_fails);
            assert_eq!(state.killed.get(), !kill_fails);
        }
    }

    #[test]
    fn launch_failures_attach_failures_and_child_error_are_saved_without_retrying_command() {
        let root = TestStateRoot::new();
        let shutdown = AtomicBool::new(false);
        for mode in 0..5 {
            let start = claimed(&root, None);
            let id = start.task.id;
            let state = match mode {
                1 => Some(spawn_next(ChildState {
                    attach_fails: true,
                    ..ChildState::default()
                })),
                2 => Some(spawn_next(ChildState {
                    missing_output: true,
                    ..ChildState::default()
                })),
                3 => Some(spawn_next(ChildState {
                    exit: Cell::new(Some(9)),
                    ..ChildState::default()
                })),
                _ => None,
            };
            if mode == 4 {
                let file = root.path().join("logs");
                std::fs::write(&file, "block directory").unwrap();
                let mut start = start;
                start.task.working_directory = file.join("cwd").to_string_lossy().into_owned();
                start.prepare_directory = true;
                execute_with::<FakeChild>(start, &shutdown);
            } else {
                execute_with::<FakeChild>(start, &shutdown);
            }
            let result = &crate::history(id).unwrap()[0];
            assert_eq!(result.status, "失败");
            assert_eq!(result.exit_code, (mode == 3).then_some(9));
            if matches!(mode, 1 | 2) {
                assert!(state.unwrap().killed.get(), "启动未完成必须回收进程");
            }
        }
    }

    #[test]
    fn standalone_demand_expires_even_without_scheduled_timeout() {
        let _root = TestStateRoot::new();
        let state = spawn_next(ChildState::default());
        let mut execution = Execution::<FakeChild>::on_demand().unwrap();
        assert!(execution.demand_active());
        execution.began -= crate::REFRESH_LIMIT + Duration::from_secs(1);
        assert!(!execution.demand_active());
        let result = execution.poll(false).unwrap();
        assert_eq!(result, "超时");
        let (ok, completion) = execution.finish(result);
        assert!(!ok && completion.is_none());
        assert!(state.killed.get());
    }

    #[test]
    fn stop_query_failure_does_not_kill_active_job_and_logs_only_once_until_recovery() {
        let root = TestStateRoot::new();
        let start = claimed(&root, None);
        let run_id = start.run_id;
        let id = start.task.id;
        let db = storage::open().unwrap();
        let child = spawn_next(ChildState::default());
        let diagnostics = crate::trace_fixture::events(|| {
            let mut execution = Execution::<FakeChild>::scheduled(start).ok().unwrap();
            for invalid in [true, false, true] {
                db.execute(
                    "UPDATE tasks SET stop=?1 WHERE id=?2",
                    rusqlite::params![if invalid { "damaged" } else { "0" }, id],
                )
                .unwrap();
                for _ in 0..2 {
                    assert_eq!(execution.poll(false), None);
                }
                assert!(!child.killed.get());
            }
            crate::stop_run(id).unwrap();
            let outcome = execution.poll(false).unwrap();
            execution.finish(outcome).1.unwrap().save();
        });
        let failures: Vec<_> = diagnostics
            .iter()
            .filter(|event| event.get("event") == Some("scheduled_stop_query_failed"))
            .collect();
        assert_eq!(
            failures.len(),
            2,
            "一次存储故障只记录一次，恢复后下一次故障可再报告"
        );
        assert_eq!(failures[0].get("run_id"), Some(run_id.to_string().as_str()));
        assert_eq!(crate::history(id).unwrap()[0].status, "已停止");
    }

    #[test]
    fn successful_child_is_not_saved_as_success_when_log_cannot_be_captured() {
        let root = TestStateRoot::new();
        let shutdown = AtomicBool::new(false);
        let start = claimed(&root, None);
        let first_id = start.task.id;
        spawn_next(ChildState {
            exit: Cell::new(Some(0)),
            polls_before_exit: Cell::new(1),
            capture_panics: true,
            ..ChildState::default()
        });
        execute_with::<FakeChild>(start, &shutdown);
        let log = crate::read_log(crate::history(first_id).unwrap()[0].id).unwrap();
        assert_eq!(log.record.status, "失败");
        assert_eq!(log.record.exit_code, Some(0));
        assert_eq!(log.stderr, "stderr\n", "另一输出流仍须保存");

        let dir = storage::data_dir().unwrap().join("scheduled-tasks-logs");
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"cannot create log inside this file").unwrap();
        let start = claimed(&root, None);
        let id = start.task.id;
        spawn_next(ChildState {
            exit: Cell::new(Some(0)),
            ..ChildState::default()
        });
        execute_with::<FakeChild>(start, &shutdown);
        assert_eq!(crate::history(id).unwrap()[0].status, "失败");
    }

    #[test]
    fn fixed_refresh_refuses_missing_or_truncated_system_shell_directory() {
        for len in [0, 260, 261] {
            assert_eq!(system_cmd_from(|_| len), Err("system_directory"));
        }
        assert_eq!(
            system_cmd_from(|buffer| {
                let value = r"C:\Windows\System32";
                for (slot, code) in buffer.iter_mut().zip(value.encode_utf16()) {
                    *slot = code;
                }
                value.len()
            })
            .unwrap(),
            std::path::Path::new(r"C:\Windows\System32\cmd.exe")
        );
    }
}
