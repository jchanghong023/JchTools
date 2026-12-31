#![allow(clippy::unwrap_used)]

use super::*;
use rusqlite::Connection;
use std::{cell::{Cell, RefCell}, io::Read, rc::Rc};

struct HistoryFixture<'a> {
    db: Rc<Connection>,
    run: &'a Run,
    stop_on: Option<&'static str>,
}

impl history::ReadRows for HistoryFixture<'_> {
    fn rows<const N: usize>(&self, operation: &str, sql: &str) -> Result<Vec<[String; N]>, String> {
        if operation == "scan_new_records" && self.stop_on == Some(operation) {
            self.db.execute_batch(
                "INSERT INTO RecordTab VALUES(42, 1740000001000, 'new message', '', '', '7', 'redomp');",
            ).unwrap();
        }
        let rows = self.db.rows(operation, sql)?;
        if self.stop_on == Some(operation) {
            self.run.request_stop();
        }
        Ok(rows)
    }
}

#[derive(Clone)]
struct ReceiptFixture {
    attempts: Arc<Mutex<Vec<UploadAttempt>>>,
    failures: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct UploadAttempt {
    name: String,
    bytes: Vec<u8>,
}

impl UploadAttempt {
    fn text(&self) -> String {
        let mut archive = zip::ZipArchive::new(io::Cursor::new(&self.bytes)).unwrap();
        let mut text = String::new();
        archive
            .by_index(0)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        text
    }
}

struct Fixture<'a> {
    run: &'a Run,
    stop_on: Option<&'static str>,
    db: Rc<Connection>,
    receipt: ReceiptFixture,
    begin: Instant,
    elapsed: Cell<Duration>,
    last_tick: Cell<(Duration, Instant)>,
    paused: Cell<bool>,
    waits: Cell<usize>,
    disconnected: Cell<bool>,
    pack_failed: Cell<bool>,
    held_queue: RefCell<Option<fs::File>>,
    recover: bool,
    on_wait: Option<fn(&Fixture<'_>, &Status)>,
}

impl<'a> Fixture<'a> {
    fn new(run: &'a Run) -> Self {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE RecordTab (RECORD_ID INTEGER PRIMARY KEY, UTCSTAMP, SHOWTEXT, CONTENT, FILELIST, GROUPID, GROUPNAME);
             INSERT INTO RecordTab VALUES(41, 1740000000000, 'old history', '', '', '7', 'redomp');",
        ).unwrap();
        Self {
            run,
            stop_on: None,
            db: Rc::new(db),
            receipt: ReceiptFixture {
                attempts: Arc::new(Mutex::new(Vec::new())),
                failures: 1,
            },
            begin: Instant::now(),
            elapsed: Cell::new(Duration::ZERO),
            last_tick: Cell::new((Duration::ZERO, Instant::now())),
            paused: Cell::new(false),
            waits: Cell::new(0),
            disconnected: Cell::new(false),
            pack_failed: Cell::new(false),
            held_queue: RefCell::new(None),
            recover: true,
            on_wait: None,
        }
    }

    fn stop_at(&self, stage: &str) {
        if self.stop_on == Some(stage) {
            self.run.request_stop();
        }
    }
}

impl<'a> Forwarding for Fixture<'a> {
    type Db = HistoryFixture<'a>;
    type Transmitter = ReceiptFixture;

    fn key(&self) -> Result<credentials::Secret, String> {
        self.stop_at("key");
        credentials::secret_from_plain(b" synthetic key ".to_vec())
    }

    fn transmitter(&self) -> Result<Self::Transmitter, Failure> {
        self.stop_at("transmitter");
        Ok(self.receipt.clone())
    }

    fn client_pid(&self) -> Result<Option<u32>, String> {
        self.stop_at("pid");
        Ok((!self.disconnected.get()).then_some(71))
    }

    fn open_history(&self, key: &str) -> Result<history::History<Self::Db>, Failure> {
        assert_eq!(key, "synthetic key");
        self.stop_at("open");
        history::History::select(
            HistoryFixture {
                db: Rc::clone(&self.db),
                run: self.run,
                stop_on: self.stop_on,
            },
            self.run.root.join("fixture-account"),
        )
    }

    fn upload(
        transmitter: Self::Transmitter,
        path: &Path,
        _state: &Mutex<RunState>,
    ) -> Result<(), UploadFailure> {
        let attempt = UploadAttempt {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            bytes: fs::read(path).unwrap(),
        };
        let mut attempts = transmitter.attempts.lock().unwrap();
        let fail = attempts.iter().filter(|prior| prior.name == attempt.name).count() < transmitter.failures;
        attempts.push(attempt);
        if fail {
            Err(UploadFailure(Cause::Upload, ClipboardFailure::Unconfirmed(
                "fixture did not confirm the batch".into(),
            )))
        } else {
            Ok(())
        }
    }

    fn paused(&self) -> bool {
        self.paused.get()
    }

    fn now(&self) -> Instant {
        self.begin + self.elapsed.get()
    }

    fn wait(&self, run: &Run, _: Duration) {
        // 只检测同一模拟时刻的停滞，不把逐秒落盘的总耗时当成上传卡死。
        let (tick, since) = self.last_tick.get();
        if tick == self.elapsed.get() {
            assert!(
                since.elapsed() < Duration::from_secs(2),
                "worker did not settle"
            );
        } else {
            self.last_tick.set((self.elapsed.get(), Instant::now()));
        }
        let status = run.snapshot_at(self.now());
        if status.phase == Phase::Stopping {
            return;
        }
        if let Some(on_wait) = self.on_wait {
            on_wait(self, &status);
            return;
        }
        let wait = self.waits.get();
        let attempts = self.receipt.attempts.lock().unwrap().len();
        if status.phase == Phase::Uploading {
            if !self.recover {
                // Stop while this batch is in flight; it must settle during shutdown.
                run.request_stop();
            } else {
                thread::yield_now();
            }
            return;
        }
        self.waits.set(wait + 1);
        match (wait, attempts, status.phase) {
            (0, 0, Phase::Running) => {
                assert_eq!(status.pending, 0);
                self.db.execute_batch("INSERT INTO RecordTab VALUES(42, 1740000001000, 'new message', '', '', '7', 'redomp');").unwrap();
                self.paused.set(true);
            }
            (1, 0, Phase::Running) => {
                assert_eq!(status.pending, 0, "paused worker must not collect");
                self.paused.set(false);
            }
            (2, 0, Phase::Batching) => {
                assert_eq!(status.pending, 1);
                self.elapsed.set(Duration::from_secs(6));
            }
            (_, 0, Phase::Batching) if self.elapsed.get() == Duration::from_secs(6) => {
                assert_eq!(status.pending, 1);
                thread::yield_now();
            }
            (_, 1, Phase::Retrying) => {
                assert_eq!(status.pending, 1);
                assert_eq!(
                    status.error.as_deref(),
                    Some("fixture did not confirm the batch")
                );
                assert_eq!(Queue::stored_count(&run.root).unwrap(), 1);
                assert_eq!(status.recovering_secs, Some(0));
                self.elapsed.set(self.elapsed.get() + Duration::from_secs(5));
            }
            (_, 2, Phase::Running) if self.elapsed.get() < CLIENT_POLL => {
                assert_eq!(status.pending, 0);
                assert_eq!(status.error, None);
                self.disconnected.set(true);
                self.elapsed.set(CLIENT_POLL);
            }
            (_, 2, Phase::Retrying) => {
                assert_eq!(
                    status.group_name, None,
                    "lost client invalidates history binding"
                );
                assert_eq!(status.recovering_secs, Some(0));
                self.disconnected.set(false);
                self.elapsed.set(CLIENT_POLL * 2);
            }
            (_, 2, Phase::Running) => {
                assert_eq!(status.group_name.as_deref(), Some("redomp"));
                assert_eq!(status.error, None);
                assert_eq!(status.recovering_secs, None);
                assert_eq!(status.pending, 0);
                run.request_stop();
            }
            _ => panic!(
                "unexpected worker state at tick {wait}: {:?}, attempts {attempts}",
                status.phase
            ),
        }
    }
}

fn starting(path: PathBuf) -> Run {
    Run::new(
        path,
        Status {
            phase: Phase::Starting,
            ..Status::default()
        },
        None,
    )
}

#[test]
fn retries_the_same_archive_after_failure_then_clears_pending_only_on_confirmation() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().join("queue"));
    let fixture = Fixture::new(&run);
    forward(&run, &fixture).unwrap();
    let attempts = fixture.receipt.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0], attempts[1]);
    assert!(attempts[0].name.ends_with("_42_42.zip"));
    let text = attempts[0].text();
    assert!(text.ends_with(" new message\n"));
    assert!(!text.contains("old history"));
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 0);
    let summary = Summary::load(&run.root);
    assert!(summary.last_message.is_some());
    assert!(summary.last_upload.unwrap().ends_with(" 上传成功"));
}

#[test]
fn manual_restart_retries_the_stopped_batch_before_new_messages_without_backfill() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().join("queue"));
    let mut fixture = Fixture::new(&run);
    fixture.recover = false;
    forward(&run, &fixture).unwrap();
    let attempts = fixture.receipt.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    let original = &attempts[0];
    assert_eq!(
        fs::read(run.root.join(&original.name)).unwrap(),
        original.bytes
    );
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 1);
    assert_eq!(run.snapshot().phase, Phase::Stopping);
    assert_eq!(
        run.snapshot().error.as_deref(),
        Some("fixture did not confirm the batch")
    );

    // 停机期间新增 43，且源库里已持久封包的那条消息发生变化。
    fixture
        .db
        .execute_batch(
            "UPDATE RecordTab SET SHOWTEXT='edited old message' WHERE RECORD_ID=42;
             INSERT INTO RecordTab VALUES(43, 1740000002000, 'offline copy', '', '', '7', 'redomp');",
        )
        .unwrap();
    let restarted = starting(run.root.clone());
    let mut resume = Fixture::new(&restarted);
    resume.db = Rc::clone(&fixture.db);
    resume.receipt.failures = 0;
    resume.on_wait = Some(|fixture, status| match status.phase {
        Phase::Uploading => {
            if fixture.waits.replace(1) == 0 {
                fixture
                    .db
                    .execute_batch(
                        "INSERT INTO RecordTab VALUES(44, 1740000003000, 'online copy', '', '', '7', 'redomp');",
                    )
                    .unwrap();
            }
            thread::yield_now();
        }
        Phase::Batching => fixture.elapsed.set(Duration::from_secs(6)),
        Phase::Running => fixture.run.request_stop(),
        other => panic!("unexpected restart state: {other:?}"),
    });
    forward(&restarted, &resume).unwrap();

    let resumed = resume.receipt.attempts.lock().unwrap();
    assert_eq!(resumed.len(), 2);
    assert_eq!(&resumed[0], original);
    assert!(resumed[1].name.ends_with("_44_44.zip"));
    let text = resumed[1].text();
    assert!(text.ends_with(" online copy\n"));
    assert!(!text.contains("offline copy"));
    assert_eq!(Queue::stored_count(&restarted.root).unwrap(), 0);
}

#[test]
fn stopping_during_initialization_never_collects_or_uploads() {
    let temp = tempfile::tempdir().unwrap();
    for stage in [
        "before",
        "key",
        "transmitter",
        "pid",
        "open",
        "history_tail",
    ] {
        let run = starting(temp.path().join(stage));
        if stage == "before" {
            run.request_stop();
        }
        let mut fixture = Fixture::new(&run);
        fixture.stop_on = Some(stage);
        forward(&run, &fixture).unwrap();
        let status = run.snapshot();
        assert_eq!(status.phase, Phase::Stopping);
        assert_eq!(status.group_name, None);
        assert!(fixture.receipt.attempts.lock().unwrap().is_empty());
        assert_eq!(fixture.waits.get(), 0);
        assert_eq!(Queue::stored_count(&run.root).unwrap(), 0);
    }
}

#[test]
fn startup_reports_missing_key_and_busy_lease_before_running_the_worker() {
    let mut controller = Controller::default();
    let err = controller
        .start_with(
            || Ok(()),
            || Ok(false),
            || panic!("acquired without a key"),
            || panic!("opened state without a lease"),
            |_| panic!("worker started"),
        )
        .unwrap_err();
    assert!(err.contains("未配置 DB Key"));
    let busy = controller
        .start_with(
            || Ok(()),
            || Ok(true),
            || Ok(None),
            || panic!("opened state without a lease"),
            |_| panic!("worker started"),
        )
        .unwrap();
    assert_eq!(busy.phase, Phase::Busy);
    assert_eq!(busy.pid, None);
}

#[test]
fn stopping_after_history_read_does_not_collect_newly_returned_messages() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().join("queue"));
    let mut fixture = Fixture::new(&run);
    fixture.stop_on = Some("scan_new_records");
    forward(&run, &fixture).unwrap();

    assert_eq!(run.snapshot().phase, Phase::Stopping);
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 0);
    assert_eq!(run.snapshot().last_message, None);
    assert!(fixture.receipt.attempts.lock().unwrap().is_empty());
}

#[test]
fn offline_client_and_mismatched_queue_owner_cannot_start_collecting() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().join("queue"));
    let fixture = Fixture::new(&run);
    fixture.disconnected.set(true);
    assert_eq!(
        forward(&run, &fixture).unwrap_err(),
        Cause::Login.failure("请先启动并登录 WeLink")
    );

    fixture.disconnected.set(false);
    let mut queue = Queue::open(&run.root, Path::new("old-account"), "other-group").unwrap();
    queue.append(&[3], || Duration::ZERO).unwrap();
    assert_eq!(
        forward(&run, &fixture).unwrap_err(),
        Cause::AccountChanged.failure("待发消息属于其他账号或群，请恢复原账号和群")
    );
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 1);
    assert!(fixture.receipt.attempts.lock().unwrap().is_empty());
}

#[test]
fn startup_releases_lease_and_keeps_current_failure_without_replaying_it_on_restart() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let name = format!(r"Local\JchTools-forwarding-{}", logging::new_operation_id());
    let mut queue = Queue::open(root, Path::new("fixture"), "7").unwrap();
    queue.append(&[99], || Duration::ZERO).unwrap();
    let mut controller = Controller::default();
    let started = controller
        .start_with(
            || Ok(()),
            || Ok(true),
            || Lease::named(&name),
            || Ok(root.to_owned()),
            |_| Err(Cause::Other.failure("fixture failure during initialization")),
        )
        .unwrap();
    assert_eq!(started.phase, Phase::Starting);
    assert_eq!(started.pending, 1);
    let run = controller.run.as_ref().unwrap();
    let (state, timeout) = run
        .wake
        .wait_timeout_while(run.lock(), Duration::from_secs(2), |state| {
            state.status.phase.active()
        })
        .unwrap();
    assert!(!timeout.timed_out());
    assert_eq!(state.status.phase, Phase::Stopped);
    assert_eq!(state.status.pid, None);
    assert_eq!(
        state.status.error.as_deref(),
        Some("fixture failure during initialization")
    );
    assert!(!Lease::occupied(&name).unwrap());
    assert_eq!(Queue::stored_count(root).unwrap(), 1);
    assert_eq!(state.status.recovering_secs, None);
    drop(state);
    for _ in 0..2 {
        let status = controller.snapshot_with(|| Ok(root.into()), || Ok(false)).unwrap();
        assert_eq!(status.error.as_deref(), Some("fixture failure during initialization"));
    }
    assert_eq!(Controller::stored_status(root).unwrap().error, None);
}

#[test]
fn changed_group_requires_immediate_attention_and_clears_without_an_upload() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().into());
    let mut fixture = Fixture::new(&run);
    fixture.on_wait = Some(|fixture, status| match fixture.elapsed.get() {
        Duration::ZERO => {
            fixture.db.execute_batch("UPDATE RecordTab SET GROUPID='8'").unwrap();
            fixture.elapsed.set(CLIENT_POLL);
        }
        elapsed if elapsed == CLIENT_POLL => {
            assert_eq!(status.phase, Phase::Retrying);
            assert!(status.error.as_deref().unwrap().contains("账号或群已变更"));
            assert_eq!(status.recovering_secs, None);
            let reply = serde_json::to_string(status).unwrap();
            let received = crate::request_with(crate::Action::Status, |_| Ok(reply)).unwrap();
            assert!(received.reminder().unwrap().contains("原账号"));
            assert_eq!(received.label(), "需要处理");
            fixture.db.execute_batch("UPDATE RecordTab SET GROUPID='7'").unwrap();
            fixture.elapsed.set(CLIENT_POLL * 2);
        }
        _ => {
            assert_eq!(status.phase, Phase::Running);
            assert_eq!(status.error, None);
            assert_eq!(status.reminder(), None);
            fixture.run.request_stop();
        }
    });
    forward(&run, &fixture).unwrap();
    run.finish(Ok(()), None);
    assert_eq!(run.snapshot().error, None);
    assert_eq!(Controller::stored_status(temp.path()).unwrap().error, None);
}

#[test]
fn stopping_before_a_failed_append_recovers_warns_about_unsaved_messages() {
    for recover in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let run = starting(temp.path().into());
        let mut fixture = Fixture::new(&run);
        fixture.recover = recover;
        fixture.on_wait = Some(|fixture, status| {
            let pending = fixture.run.root.join("pending.json");
            match fixture.waits.get() {
                0 => {
                    // 让本轮队列替换失败，不依赖真实磁盘余量或用户权限。
                    fs::create_dir(pending).unwrap();
                    fixture.db.execute_batch(
                        "INSERT INTO RecordTab VALUES(42, 1740000001000, 'new message', '', '', '7', 'redomp');",
                    ).unwrap();
                }
                1 => {
                    assert_eq!(status.phase, Phase::Retrying);
                    assert_eq!(status.pending, 0);
                    assert!(status.error.as_deref().unwrap().contains("保存"));
                    assert!(status.reminder().unwrap().contains("磁盘空间"));
                    let warnings = fixture.run.exit(app_exit::Phase::Prepare).unwrap();
                    assert!(warnings.iter().any(|warning| {
                        warning.contains("新消息未保存") && warning.contains("不会自动补发")
                    }));
                    fixture.run.exit(app_exit::Phase::Cancel).unwrap();
                    fs::remove_dir(pending).unwrap();
                    if !fixture.recover {
                        fixture.run.request_stop();
                    }
                }
                2 => {
                    assert_eq!(status.pending, 1);
                    assert!(status.error.is_none());
                    let warnings = fixture.run.exit(app_exit::Phase::Prepare).unwrap();
                    assert_eq!(warnings, ["WeLink 黄区转发（保留未确认消息）"]);
                    fixture.run.request_stop();
                }
                _ => panic!("停止后不应继续采集"),
            }
            fixture.waits.set(fixture.waits.get() + 1);
        });
        forward(&run, &fixture).unwrap();
        run.finish(Ok(()), None);
        let stopped = run.snapshot();
        assert_eq!(stopped.phase, Phase::Stopped);
        assert_eq!(stopped.pending, usize::from(recover));
        if recover {
            assert!(stopped.error.is_none());
        } else {
            assert!(stopped.reminder().unwrap().contains("不会自动补发"));
            assert!(stopped.error.unwrap().contains("新消息未保存"));
        }
        assert!(Controller::stored_status(temp.path()).unwrap().error.is_none());
    }
}

#[test]
fn message_arriving_during_pack_is_durable_before_stopping_at_first_upload() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().into());
    let mut fixture = Fixture::new(&run);
    let mut queue = Queue::open(&run.root, &run.root.join("fixture-account"), "7").unwrap();
    queue.append(&[41], || Duration::ZERO).unwrap();
    drop(queue);
    fixture.on_wait = Some(|fixture, status| {
        if fixture.waits.replace(1) == 0 {
            fixture.db.execute_batch(
                "INSERT INTO RecordTab VALUES(42, 1740000001000, 'during pack', '', '', '7', 'redomp');",
            ).unwrap();
            fixture.elapsed.set(POLL);
        }
        match status.phase {
            Phase::Batching => thread::yield_now(),
            Phase::Uploading => fixture.run.request_stop(),
            other => panic!("封包期间出现意外状态：{other:?}"),
        }
    });
    forward(&run, &fixture).unwrap();
    let attempts = fixture.receipt.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].name.ends_with("_41_41.zip"));
    assert!(!attempts[0].text().contains("during pack"));
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 2);
}

#[test]
fn failed_pack_collects_on_the_failure_tick_and_warns_until_republished() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().into());
    let mut fixture = Fixture::new(&run);
    let mut queue = Queue::open(&run.root, &run.root.join("fixture-account"), "7").unwrap();
    queue.append(&[41], || Duration::ZERO).unwrap();
    drop(queue);
    // 超出日期范围的库记录在封包线程中失败；恢复源数据后重试同一批。
    fixture.db.execute_batch("UPDATE RecordTab SET UTCSTAMP=9223372036854775807").unwrap();
    fixture.on_wait = Some(|fixture, status| {
        let inserted = fixture.waits.get();
        assert_eq!(Queue::stored_count(&fixture.run.root).unwrap(), 1 + inserted);
        assert_eq!(status.pending, 1 + inserted);
        if status.phase == Phase::Uploading {
            assert!(fixture.pack_failed.get());
            assert!(status.error.is_none());
            assert!(Summary::load(&fixture.run.root).error.is_none());
            fixture.run.request_stop();
            return;
        }
        assert!(fixture.receipt.attempts.lock().unwrap().is_empty());
        if !fixture.pack_failed.get() && status.phase == Phase::Batching {
            fixture.db.execute(
                "INSERT INTO RecordTab VALUES(?1, 1740000001000, 'next', '', '', '7', 'redomp')",
                [42 + inserted as u64],
            ).unwrap();
            fixture.waits.set(inserted + 1);
        } else {
            assert_eq!(status.phase, Phase::Retrying);
            assert_eq!(status.cause, Some(Cause::Storage));
            assert!(status.reminder().unwrap().contains("磁盘空间"));
            assert!(Summary::load(&fixture.run.root).error.is_some());
            if !fixture.pack_failed.replace(true) {
                fixture.db.execute_batch("UPDATE RecordTab SET UTCSTAMP=1740000000000 WHERE RECORD_ID=41").unwrap();
            }
        }
        thread::yield_now();
    });
    forward(&run, &fixture).unwrap();
    assert!(fixture.waits.get() > 0);
    assert_eq!(fixture.receipt.attempts.lock().unwrap().len(), 1);
}

#[test]
fn retry_wait_collects_each_second_and_stops_before_next_submission() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().into());
    let mut fixture = Fixture::new(&run);
    fixture.receipt.failures = usize::MAX;
    fixture.on_wait = Some(|fixture, status| {
        let seconds = fixture.elapsed.get().as_secs();
        let insert = |id: u64| {
            fixture.db.execute(
                "INSERT INTO RecordTab VALUES(?1, 1740000001000, 'message', '', '', '7', 'redomp')",
                [id],
            ).unwrap();
        };
        match status.phase {
            Phase::Running => insert(42),
            Phase::Batching => fixture.elapsed.set(Duration::from_secs(5)),
            Phase::Uploading => {
                if seconds > 5 {
                    assert_eq!(status.recovering_secs, Some(seconds - 5));
                    assert!(status.error.is_some());
                }
                thread::yield_now();
            }
            Phase::Retrying => {
                let elapsed = seconds - 5;
                assert_eq!(status.recovering_secs, Some(elapsed));
                if elapsed == 59 || elapsed == 60 {
                    let reply = serde_json::to_string(status).unwrap();
                    let received = crate::request_with(crate::Action::Status, |_| Ok(reply)).unwrap();
                    if elapsed == 59 {
                        assert!(received.reminder().is_none());
                    } else {
                        assert!(received.reminder().unwrap().contains("GreeneTrans"));
                    }
                }
                assert_eq!(Queue::stored_count(&fixture.run.root).unwrap() as u64, elapsed + 1);
                let expected = [0, 5, 15, 35, 65, 95].partition_point(|&t| t <= elapsed);
                assert_eq!(fixture.receipt.attempts.lock().unwrap().len(), expected);
                if elapsed == 124 {
                    fixture.run.request_stop();
                } else {
                    insert(43 + elapsed);
                    fixture.elapsed.set(fixture.elapsed.get() + POLL);
                }
            }
            other => panic!("unexpected state: {other:?}"),
        }
    });
    forward(&run, &fixture).unwrap();
    run.finish(Ok(()), None);
    let attempts = fixture.receipt.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 6);
    assert!(attempts.iter().all(|attempt| attempt == &attempts[0]));
    let stopped = Controller::stored_status(temp.path()).unwrap();
    assert_eq!(stopped.pending, 125);
    assert_eq!(stopped.recovering_secs, None);
    assert_eq!(stopped.error.as_deref(), Some("fixture did not confirm the batch"));
    assert!(stopped.reminder().unwrap().contains("GreeneTrans"));
}

#[test]
fn confirmed_upload_resets_the_next_batch_delay_and_recovery_clock() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().into());
    let mut fixture = Fixture::new(&run);
    fixture.receipt.failures = 2;
    fixture.on_wait = Some(|fixture, status| {
        let count = fixture.receipt.attempts.lock().unwrap().len();
        let seconds = fixture.elapsed.get().as_secs();
        match (status.phase, count) {
            (Phase::Uploading, _) => thread::yield_now(),
            (Phase::Running, 0 | 3) => {
                assert_eq!(status.pending, 0);
                assert_eq!(status.recovering_secs, None);
                assert_eq!(status.reminder(), None);
                fixture.db.execute(
                    "INSERT INTO RecordTab VALUES(?1, 1740000001000, 'message', '', '', '7', 'redomp')",
                    [if count == 0 { 42 } else { 43 }],
                ).unwrap();
            }
            (Phase::Batching, 0) if seconds == 0 => fixture.elapsed.set(Duration::from_secs(5)),
            (Phase::Batching, 3) if seconds == 20 => fixture.elapsed.set(Duration::from_secs(25)),
            (Phase::Batching, _) => thread::yield_now(),
            (Phase::Retrying, 1 | 2 | 4) => {
                let (expected, recovery, delay) = match count {
                    1 => (5, 0, 5),
                    2 => (10, 5, 10),
                    _ => (25, 0, 5),
                };
                assert_eq!(seconds, expected);
                assert_eq!(status.recovering_secs, Some(recovery));
                fixture.elapsed.set(Duration::from_secs(seconds + delay));
            }
            (Phase::Retrying, 5) => {
                assert_eq!(seconds, 30);
                assert_eq!(status.recovering_secs, Some(5));
                fixture.run.request_stop();
            }
            other => panic!("意外的批次状态：{other:?}"),
        }
    });
    forward(&run, &fixture).unwrap();
    let attempts = fixture.receipt.attempts.lock().unwrap();
    assert!(attempts[0].name.ends_with("_42_42.zip"));
    assert!(attempts[3].name.ends_with("_43_43.zip"));
    assert_eq!(attempts[3], attempts[4]);
}

#[test]
fn confirmed_batch_retries_only_local_save_and_keeps_the_next_messages() {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().into());
    let mut fixture = Fixture::new(&run);
    fixture.receipt.failures = 0;
    let mut queue = Queue::open(&run.root, &run.root.join("fixture-account"), "7").unwrap();
    queue.append(&[38], || Duration::ZERO).unwrap();
    let zip = queue.pack(Duration::from_secs(5), |_, path| {
        fs::write(path, b"original").map_err(|error| Failure::storage(error.to_string()))
    }).unwrap().unwrap();
    queue.append(&[39, 40], || Duration::ZERO).unwrap();
    drop(queue);
    *fixture.held_queue.borrow_mut() = Some(fs::OpenOptions::new().read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(run.root.join("pending.json")).unwrap());
    fixture.on_wait = Some(|fixture, status| {
        let root = &fixture.run.root;
        if status.last_upload.is_some() {
            assert!(fixture.paused.get());
            assert!(status.last_upload.as_deref().unwrap().ends_with("上传成功"));
            assert_eq!(status.pending, 2);
            assert!(status.error.is_none());
            fixture.run.request_stop();
        } else if status.error.is_some() {
            assert!(status.reminder().unwrap().contains("磁盘空间"));
            assert_eq!(Queue::stored_count(root).unwrap(), 3);
            assert_eq!(fixture.receipt.attempts.lock().unwrap().len(), 1);
            // 保持锁再轮询一次；松锁后暂停采集和新提交，但允许在途确认落盘。
            if fixture.waits.replace(1) != 0 {
                fixture.paused.set(true);
                drop(fixture.held_queue.take());
            }
        } else {
            thread::yield_now();
        }
    });
    forward(&run, &fixture).unwrap();
    let attempts = fixture.receipt.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].bytes, b"original");
    assert!(!zip.exists());
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 2);
    let mut recovered = Queue::open(&run.root, &run.root.join("fixture-account"), "7").unwrap();
    recovered.pack(Duration::ZERO, |ids, path| {
        assert_eq!(ids, [39, 40]);
        fs::write(path, b"next").map_err(|error| Failure::storage(error.to_string()))
    }).unwrap().unwrap();
}
