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
        inherited_directory: None,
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
    let command = command(&task);
    assert!(!work.exists(), "普通任务不创建工作目录");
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

    task.shell = "powershell.exe".into();
    task.command = "Write-Output ok".into();
    let command = super::command(&task);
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

    task.environment.insert("FOO".into(), "bar".into());
    let command = super::command(&task);
    assert!(command.get_envs().any(|(key, value)| {
        key.to_string_lossy() == "FOO"
            && value.is_some_and(|value| value.to_string_lossy() == "bar")
    }));

    task.working_directory = String::new();
    let command = super::command(&task);
    assert_eq!(command.get_current_dir(), None);
}

#[cfg(windows)]
#[test]
fn fixed_refresh_uses_system_shell_and_excludes_the_current_directory_from_lookup() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    let search = std::env::join_paths([Path::new("."), root.path(), Path::new("bin")]).unwrap();
    let refresh = refresh_command(&work, &search).unwrap();
    assert_eq!(Path::new(refresh.get_program()), system_cmd().unwrap());
    assert_eq!(refresh.get_current_dir(), Some(work.as_path()));
    assert!(refresh.get_envs().any(|(key, value)| {
        key == "NoDefaultCurrentDirectoryInExePath" && value == Some(std::ffi::OsStr::new("1"))
    }));
    let path = refresh
        .get_envs()
        .find(|(key, _)| *key == "PATH")
        .unwrap()
        .1
        .unwrap();
    assert_eq!(std::env::split_paths(path).collect::<Vec<_>>(), [root.path()]);
    let empty = refresh_command(&work, std::ffi::OsStr::new("")).unwrap();
    let path = empty.get_envs().find(|(key, _)| *key == "PATH").unwrap().1.unwrap();
    assert_eq!(Path::new(path), system_cmd().unwrap().parent().unwrap());

    let task = dummy_task(&work, "cmd.exe", REFRESH_COMMAND);
    let user = command(&task);
    assert_eq!(user.get_program(), "cmd.exe");
    assert!(!user.get_envs().any(|(key, _)| key == "PATH"));
}

#[test]
fn history_flush_persists_tail_and_tolerates_missing_writer() {
    let root = TestStateRoot::new();
    let task = dummy_task(root.path(), "cmd.exe", "echo ok");
    let id = storage::save(&task).unwrap();
    storage::request_run(id).unwrap();
    let starts = storage::poll().unwrap();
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
    let starts = storage::poll().unwrap();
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
fn execute_with_shutdown_pending_saves_stopped_without_launching() {
    let root = TestStateRoot::new();
    let task = dummy_task(root.path(), "cmd.exe", "echo ok");
    let id = storage::save(&task).unwrap();
    storage::request_run(id).unwrap();
    let starts = storage::poll().unwrap();
    let start = starts.into_iter().next().unwrap();
    let shutdown = AtomicBool::new(true);
    assert!(execute(start, &shutdown).is_none());
    let history = storage::Observer::open().unwrap().history(id).unwrap();
    assert_eq!(history[0].status, "已停止");
}

#[cfg(windows)]
#[test]
fn locked_result_file_allows_recovery_without_settling_twice() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = TestStateRoot::new();
    let id = storage::save(&dummy_task(root.path(), "cmd.exe", "echo ok")).unwrap();
    storage::request_run(id).unwrap();
    let start = storage::poll().unwrap().pop().unwrap();
    let failure = Completion::launch_failed(&start, "创建进程", None);
    storage::save_pending_results(&[failure]).unwrap();
    let path = storage::data_dir().unwrap().join("scheduled-tasks-results.json");
    // 允许读取但不共享删除权限，模拟补写提交后清理被占用。
    let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
    let events = crate::trace_fixture::events(|| storage::recover().unwrap());
    assert!(events.iter().any(|event| event.get("event") == Some("scheduled_results_cleanup_failed")));
    assert!(path.is_file());
    drop(held);

    // 重复结算会再次插入同一条启动失败详情，触发主键冲突。
    storage::recover().unwrap();
    assert!(!path.exists());
    let history = crate::history(id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, "失败");
    assert_eq!(history[0].launch_failure.as_deref(), Some("无法创建进程"));
    assert!(storage::poll().unwrap().is_empty());
}

#[test]
fn completion_retries_rejected_storage_write_without_regressing_run_state() {
    let root = TestStateRoot::new();
    let id = crate::save(&dummy_task(root.path(), "cmd.exe", "echo ok")).unwrap();
    crate::run_now(id).unwrap();
    let start = storage::poll().unwrap().pop().unwrap();
    let db = storage::open().unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_result BEFORE UPDATE OF ended ON runs \
         BEGIN SELECT RAISE(ABORT, 'fixture: temporarily unavailable'); END;",
    )
    .unwrap();
    let mut attempts = 0;
    let completion = Completion::unstarted(&start, "失败");
    let traces = crate::trace_fixture::events(|| {
        assert!(!completion.save_with_delay(|_| {
            attempts += 1;
            if attempts == 20 {
                assert_eq!(crate::history(id).unwrap()[0].status, "运行中");
            }
        }));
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
    let mut pending = vec![completion];
    crate::service::retry_completions(&mut pending);
    assert_eq!(pending.len(), 1);
    db.execute_batch("DROP TRIGGER refuse_result").unwrap();
    crate::service::retry_completions(&mut pending);
    assert!(pending.is_empty());
    assert_eq!(crate::history(id).unwrap()[0].status, "失败");
    assert!(!crate::list().unwrap().tasks[0].running);
}

#[test]
fn failed_snapshot_replacement_preserves_old_output_and_reports_failure() {
    let root = TestStateRoot::new();
    let id = crate::save(&dummy_task(root.path(), "cmd.exe", "echo ok")).unwrap();
    crate::run_now(id).unwrap();
    let start = storage::poll().unwrap().pop().unwrap();
    let pending = storage::data_dir().unwrap().join("scheduled-tasks-logs").join(format!("{}.pending", start.run_id));
    let mut history = History::new(start);
    let (output, tail) = output_with(b"first", b"");
    history.flush(&output);
    std::fs::create_dir(&pending).unwrap();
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
    assert_eq!(crate::read_log(history.start.run_id).unwrap().stdout, "first");
    std::fs::remove_dir(&pending).unwrap();
    history.flush(&output);
    let recovered = crate::read_log(history.start.run_id).unwrap();
    assert!(recovered.record.truncated);
    assert_eq!(recovered.stdout.as_bytes(), &bytes);
}

#[cfg(windows)]
mod simulated {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::os::windows::process::ExitStatusExt;
    use std::rc::Rc;

    #[derive(Default)]
    struct ChildState {
        exit: Cell<Option<u32>>,
        descendants: Cell<u32>,
        killed: Cell<bool>,
        closed: Cell<bool>,
        wait_fails: Cell<bool>,
        query_fails: Cell<bool>,
        missing_output: bool,
        attach_fails: bool,
        terminate_fails: bool,
        capture_panics: bool,
        polls_before_exit: Cell<u32>,
    }

    struct FakeChild(Rc<ChildState>);

    thread_local! {
        static CHILDREN: RefCell<VecDeque<Rc<ChildState>>> = const { RefCell::new(VecDeque::new()) };
    }

    fn spawn_next(state: ChildState) -> Rc<ChildState> {
        let child = Rc::new(state);
        CHILDREN.with_borrow_mut(|queue| queue.push_back(Rc::clone(&child)));
        child
    }

    struct Captured {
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
                .ok_or_else(|| Some(std::io::Error::from_raw_os_error(2)))
        }

        fn attach(&mut self) -> Result<(), Option<std::io::Error>> {
            if self.0.attach_fails {
                self.0.killed.set(true);
                return Err(Some(std::io::Error::from_raw_os_error(5)));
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

        fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
            if self.0.wait_fails.get() {
                return Err(std::io::Error::from_raw_os_error(6));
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
        storage::poll().unwrap().pop().unwrap()
    }

    #[test]
    fn stopped_claim_never_spawns_the_command() {
        let root = TestStateRoot::new();
        let start = claimed(&root, None);
        let id = start.task.id;
        crate::stop_run(id, start.run_id).unwrap();
        spawn_next(ChildState {
            exit: Cell::new(Some(0)),
            ..ChildState::default()
        });
        assert!(execute_with::<FakeChild>(start, &AtomicBool::new(false)).is_none());
        assert_eq!(CHILDREN.with_borrow_mut(|queue| queue.drain(..).count()), 1);
        assert_eq!(crate::history(id).unwrap()[0].status, "已停止");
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
        let mut execution = Execution::<FakeChild>::scheduled(start, &AtomicBool::new(false))
            .ok()
            .unwrap();
        assert_eq!(execution.poll(false), None, "主进程退出时仍等待整个 Job");
        state.descendants.set(0);
        let result = execution.poll(false).unwrap();
        execution.finish(result).save();
        assert_eq!(crate::history(id).unwrap()[0].id, run_id);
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
        for (action, expected, kill_fails, close_job) in [
            ("manual", "已停止", false, false),
            ("deadline", "超时", false, false),
            ("wait", "失败", true, true),
            ("job", "失败", false, true),
            ("shutdown", "已停止", false, false),
        ] {
            let start = claimed(&root, Some(60));
            let id = start.task.id;
            let state = spawn_next(ChildState {
                terminate_fails: kill_fails,
                descendants: Cell::new(1),
                ..ChildState::default()
            });
            let mut execution = Execution::<FakeChild>::scheduled(start, &AtomicBool::new(false)).ok().unwrap();
            execution.history.last_flush -= Duration::from_secs(1);
            assert_eq!(execution.poll(false), None);
            match action {
                "manual" => crate::stop_run(id, execution.history.start.run_id).unwrap(),
                "deadline" => execution.began -= Duration::from_secs(61),
                "wait" => state.wait_fails.set(true),
                "job" => state.query_fails.set(true),
                _ => {}
            }
            let outcome = execution.poll(action == "shutdown").unwrap();
            execution.finish(outcome).save();
            assert_eq!(crate::history(id).unwrap()[0].status, expected);
            assert_eq!(state.closed.get(), close_job);
            assert_eq!(state.killed.get(), !kill_fails);
        }
    }

    #[test]
    fn launch_failures_attach_failures_and_child_error_are_saved_without_retrying_command() {
        let root = TestStateRoot::new();
        let shutdown = AtomicBool::new(false);
        for mode in 0..4 {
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
            assert!(execute_with::<FakeChild>(start, &shutdown).is_none());
            let result = &crate::history(id).unwrap()[0];
            assert_eq!(result.status, "失败");
            assert_eq!(result.exit_code, (mode == 3).then_some(9));
            let log = crate::read_log(result.id).unwrap();
            match mode {
                0 => assert!(log.record.launch_failure.unwrap().contains("创建进程")),
                1 => assert!(log.record.launch_failure.unwrap().contains("进程组")),
                2 => assert!(log.record.launch_failure.unwrap().contains("输出管道")),
                _ => assert!(log.record.launch_failure.is_none()),
            }
            if matches!(mode, 1 | 2) {
                assert!(state.unwrap().killed.get(), "启动未完成必须回收进程");
            }
        }
    }

    #[test]
    fn refresh_does_not_start_after_cancellation_or_accept_a_missing_command() {
        let root = tempfile::tempdir().unwrap();
        let child = spawn_next(ChildState {
            exit: Cell::new(Some(9009)),
            polls_before_exit: Cell::new(1),
            ..ChildState::default()
        });
        assert!(crate::refresh_codeagent(&|| true).unwrap_err().contains("取消"));
        let run = |cancel| refresh_at::<FakeChild>(root.path(), &|| cancel);
        assert!(run(true).unwrap_err().contains("取消"));
        let events = crate::trace_fixture::events(|| {
            let error = run(false).unwrap_err();
            assert!(error.contains("9009") && error.contains("PATH"));
        });
        assert!(events.iter().any(|event| event.get("event") == Some("codeagent_test_spawned")
            && event.get("peer_pid") == Some("17")));
        assert!(events.iter().any(|event| event.get("event") == Some("codeagent_test_failed")
            && event.get("reason").is_some_and(|reason| reason.contains("9009"))));
        assert_eq!(child.polls_before_exit.get(), 0);
        assert!(root.path().join("JchTools/codeagent-refresh").is_dir());
        spawn_next(ChildState { exit: Cell::new(Some(0)), ..ChildState::default() });
        run(false).unwrap();
    }

    #[test]
    fn refresh_rejects_zero_exit_first_observed_after_deadline() {
        let root = tempfile::tempdir().unwrap();
        let child = spawn_next(ChildState { exit: Cell::new(Some(0)), ..ChildState::default() });
        let limit = Duration::from_secs(60);
        let checks = Cell::new(0);
        let result = refresh_with_clock::<FakeChild>(root.path(), limit, &|| false, |_| {
            checks.set(checks.get() + 1);
            if checks.get() == 1 { Duration::ZERO } else { limit }
        });
        assert!(result.unwrap_err().contains("超时"));
        assert!(child.killed.get());
    }

    #[test]
    fn refresh_reports_both_the_interruption_and_failed_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let child = spawn_next(ChildState {
            terminate_fails: true,
            ..ChildState::default()
        });
        let events = crate::trace_fixture::events(|| {
            let error = refresh_with::<FakeChild>(root.path(), Duration::ZERO, &|| false).unwrap_err();
            assert!(error.contains("超时") && error.contains("终止进程组"), "{error}");
        });
        let cleanup = events.iter().find(|event|
            event.get("event") == Some("codeagent_test_cleanup_failed")).unwrap();
        assert_eq!(cleanup.get("stage"), Some("终止进程组"));
        assert_eq!(cleanup.get("error_kind"), Some("PermissionDenied"));
        assert_eq!(cleanup.get("peer_pid"), Some("17"));
        assert!(child.closed.get(), "终止失败后应关闭进程组");
        let error = std::io::Error::new(ErrorKind::PermissionDenied, "missing-refresh-executable");
        let message = refresh_error("创建刷新进程", Some(&error));
        assert!(message.contains("创建刷新进程"));
        assert!(!message.contains("missing-refresh-executable"));
    }

    #[test]
    fn standalone_refresh_reports_safe_launch_exit_and_wait_failures_without_task_records() {
        let root = TestStateRoot::new();
        let work = root.path().join("refresh-work");
        let refresh = || refresh_with::<FakeChild>(&work, REFRESH_LIMIT, &|| false);
        let message = refresh().unwrap_err();
        assert!(message.contains("创建刷新进程") && message.contains("系统错误码 2"));

        let attached = spawn_next(ChildState {
            attach_fails: true,
            ..ChildState::default()
        });
        let message = refresh().unwrap_err();
        assert!(message.contains("挂接进程组") && message.contains("系统错误码 5"));
        assert!(attached.killed.get());

        spawn_next(ChildState {
            exit: Cell::new(Some(9)),
            ..ChildState::default()
        });
        assert_eq!(
            refresh().unwrap_err(),
            "CodeAgent 刷新失败：命令执行未成功（退出码 9）"
        );

        let waiting = spawn_next(ChildState {
            wait_fails: Cell::new(true),
            ..ChildState::default()
        });
        let message = refresh().unwrap_err();
        assert!(message.contains("查询进程退出状态") && message.contains("系统错误码 6"));
        assert!(waiting.killed.get());

        spawn_next(ChildState {
            exit: Cell::new(Some(0)),
            ..ChildState::default()
        });
        refresh().unwrap();

        let blocker = root.path().join("hidden-directory-name");
        std::fs::write(&blocker, b"blocker").unwrap();
        let message =
            refresh_with::<FakeChild>(&blocker.join("child"), REFRESH_LIMIT, &|| false).unwrap_err();
        assert!(message.contains("创建刷新工作目录") && message.contains("系统错误码"));
        assert!(!message.contains("hidden-directory-name"));

        assert!(!storage::data_dir()
            .unwrap()
            .join("scheduled-tasks.sqlite3")
            .exists());
    }

    #[test]
    fn standalone_refresh_cancels_and_times_out_the_process_tree() {
        let root = tempfile::tempdir().unwrap();
        for (cancel, expected) in [(true, "已取消"), (false, "超时")] {
            let child = spawn_next(ChildState {
                exit: Cell::new(Some(0)),
                descendants: Cell::new(1),
                ..ChildState::default()
            });
            let calls = Cell::new(0);
            let error = refresh_with::<FakeChild>(root.path(), Duration::ZERO, &|| {
                calls.set(calls.get() + 1);
                cancel && calls.get() > 1
            })
            .unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(child.killed.get());
            assert_eq!(child.descendants.get(), 0);
        }
    }

    #[test]
    fn user_task_still_records_process_query_failure_after_builtin_retirement() {
        let root = TestStateRoot::new();
        let start = claimed(&root, None);
        let id = start.task.id;
        let child = spawn_next(ChildState {
            wait_fails: Cell::new(true),
            ..ChildState::default()
        });
        let events = crate::trace_fixture::events(|| {
            assert!(execute_with::<FakeChild>(start, &AtomicBool::new(false)).is_none());
        });
        let failure = events.iter().find(|event|
            event.get("event") == Some("scheduled_run_wait_failed")).unwrap();
        assert_eq!(failure.get("step"), Some("查询进程退出状态"));
        assert_eq!(failure.get("peer_pid"), Some("17"));
        assert!(child.killed.get());
        assert_eq!(crate::history(id).unwrap()[0].status, "失败");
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
            let mut execution = Execution::<FakeChild>::scheduled(start, &AtomicBool::new(false)).ok().unwrap();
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
            crate::stop_run(id, run_id).unwrap();
            let outcome = execution.poll(false).unwrap();
            execution.finish(outcome).save();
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
        assert!(execute_with::<FakeChild>(start, &shutdown).is_none());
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
        assert!(execute_with::<FakeChild>(start, &shutdown).is_none());
        assert_eq!(crate::history(id).unwrap()[0].status, "失败");
    }

    #[test]
    fn fixed_refresh_refuses_missing_or_truncated_system_shell_directory() {
        assert!(system_cmd_from(|_| 0)
            .unwrap_err()
            .contains("读取系统命令解释器目录"));
        for len in [260, 261] {
            assert!(system_cmd_from(|_| len).unwrap_err().contains("目录过长"));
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
