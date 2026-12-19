#![allow(clippy::unwrap_used)]

use super::*;
use rusqlite::Connection;
use std::{cell::Cell, io::Read, rc::Rc};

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
    attempts: Arc<Mutex<Vec<(String, String)>>>,
    fail_first: bool,
}

struct Fixture<'a> {
    run: &'a Run,
    stop_on: Option<&'static str>,
    db: Rc<Connection>,
    receipt: ReceiptFixture,
    begin: Instant,
    elapsed: Cell<Duration>,
    paused: Cell<bool>,
    waits: Cell<usize>,
    disconnected: Cell<bool>,
    recover: bool,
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
                fail_first: true,
            },
            begin: Instant::now(),
            elapsed: Cell::new(Duration::ZERO),
            paused: Cell::new(false),
            waits: Cell::new(0),
            disconnected: Cell::new(false),
            recover: true,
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

    fn transmitter(&self) -> Result<Self::Transmitter, String> {
        self.stop_at("transmitter");
        Ok(self.receipt.clone())
    }

    fn client_pid(&self) -> Result<Option<u32>, String> {
        self.stop_at("pid");
        Ok((!self.disconnected.get()).then_some(71))
    }

    fn open_history(&self, key: &str) -> Result<history::History<Self::Db>, String> {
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

    fn upload(transmitter: Self::Transmitter, path: &Path) -> Result<(), String> {
        let mut archive = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        let mut json_or_text = String::new();
        archive
            .by_index(0)
            .unwrap()
            .read_to_string(&mut json_or_text)
            .unwrap();
        let mut attempts = transmitter.attempts.lock().unwrap();
        attempts.push((
            path.file_name().unwrap().to_string_lossy().into_owned(),
            json_or_text,
        ));
        if transmitter.fail_first && attempts.len() == 1 {
            Err("fixture did not confirm the batch".into())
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
        assert!(
            self.begin.elapsed() < Duration::from_secs(2),
            "worker did not settle"
        );
        let status = run.snapshot();
        if status.phase == Phase::Stopping {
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
            (_, 1, Phase::Retrying) => {
                assert_eq!(status.pending, 1);
                assert_eq!(
                    status.error.as_deref(),
                    Some("fixture did not confirm the batch")
                );
                assert_eq!(Queue::stored_count(&run.root).unwrap(), 1);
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
                self.disconnected.set(false);
                self.elapsed.set(CLIENT_POLL * 2);
            }
            (_, 2, Phase::Running) => {
                assert_eq!(status.group_name.as_deref(), Some("redomp"));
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
    assert!(attempts[0].0.ends_with("_42_42.zip"));
    assert!(attempts[0].1.ends_with(" new message\n"));
    assert!(!attempts[0].1.contains("old history"));
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 0);
    let summary = Summary::load(&run.root);
    assert!(summary.last_message.is_some());
    assert!(summary.last_upload.unwrap().ends_with(" 上传成功"));
}

#[test]
fn stopping_drains_the_existing_batch_without_confirming_failed_upload() {
    let temp = tempfile::tempdir().unwrap();
    let run = starting(temp.path().join("queue"));
    let mut fixture = Fixture::new(&run);
    fixture.recover = false;
    forward(&run, &fixture).unwrap();
    let attempts = fixture.receipt.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(run.root.join(&attempts[0].0).is_file());
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 1);
    assert_eq!(run.snapshot().phase, Phase::Stopping);
    assert_eq!(
        run.snapshot().error.as_deref(),
        Some("fixture did not confirm the batch")
    );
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
        "请先启动并登录 WeLink"
    );

    fixture.disconnected.set(false);
    let mut queue = Queue::open(&run.root, Path::new("old-account"), "other-group").unwrap();
    queue.append(&[3], || Duration::ZERO).unwrap();
    assert_eq!(
        forward(&run, &fixture).unwrap_err(),
        "待发消息属于其他账号或群，请恢复原账号和群"
    );
    assert_eq!(Queue::stored_count(&run.root).unwrap(), 1);
    assert!(fixture.receipt.attempts.lock().unwrap().is_empty());
}

#[test]
fn startup_releases_lease_and_persists_worker_error_without_losing_pending() {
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
            |_| Err("fixture failure during initialization".into()),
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
    assert_eq!(Summary::load(root).error, state.status.error);
}
