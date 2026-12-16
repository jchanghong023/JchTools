#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};

use serde_json::json;

use super::{
    lock, thread, Arc, Config, Duration, Event, Fault, Instant, Job, Ledger, Mutex, NaiveDate,
    NaiveDateTime, Node, Sample, Services, TimeDelta, Totals, Uuid, Value,
};

const TODAY: i32 = 20_261_215;
const TOMORROW: i32 = 20_261_216;
const TEST_WAIT: Duration = Duration::from_secs(3);

type Call = dyn Fn(&str, &mut dyn FnMut(Event) -> bool, &dyn Fn() -> bool) -> (Sample, Option<Fault>)
    + Send
    + Sync;
type Refresh = dyn Fn(&dyn Fn() -> bool) -> bool + Send + Sync;

#[derive(Clone)]
struct Fake {
    now: NaiveDateTime,
    token: Arc<Mutex<String>>,
    call: Arc<Call>,
    refresh: Arc<Refresh>,
}

impl Fake {
    fn new() -> Self {
        Self {
            now: NaiveDate::from_ymd_opt(2026, 12, 15)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            token: Arc::new(Mutex::new("synthetic-token".to_owned())),
            call: Arc::new(|_, emit, _| {
                let _ = emit(Event::Started);
                let _ = emit(Event::Usage(Totals {
                    input: 6,
                    output: 4,
                    total: 10,
                }));
                (
                    Sample {
                        success: true,
                        ..Sample::default()
                    },
                    None,
                )
            }),
            refresh: Arc::new(|_| panic!("该路径不应刷新凭据")),
        }
    }
}

impl Services for Fake {
    fn now(&self) -> NaiveDateTime {
        self.now
    }

    fn token(&self) -> Result<String, String> {
        Ok(lock(&self.token).clone())
    }

    fn refresh(&self, cancel: &dyn Fn() -> bool) -> bool {
        (self.refresh)(cancel)
    }

    fn call(
        &self,
        _body: &Value,
        token: &str,
        _deadline: Instant,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> (Sample, Option<Fault>) {
        (self.call)(token, emit, cancel)
    }
}

fn config(limit: Option<u64>) -> Config {
    Config {
        sharing: true,
        capacity: 2,
        daily_limit: limit,
        ..Config::default()
    }
}

fn job(config: &Config, day: i32, retry: bool) -> Job {
    Job {
        request: Uuid::new_v4(),
        attempt: Uuid::new_v4(),
        day,
        body: json!({"model": config.model, "messages":[{"role":"user", "content":"测试"}]}),
        retry,
        remaining_ms: 10_000,
    }
}

fn run(
    node: &Arc<Node>,
    generation: Uuid,
    job: &Job,
    fake: &Fake,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<Fault>, Fault> {
    let mut result = None;
    node.execute(
        generation,
        job,
        &mut |event| {
            if let Event::Finished(_, fault) = event {
                result = Some(fault);
            }
            true
        },
        cancelled,
        fake,
    )?;
    Ok(result.expect("成功执行的传输必须收到结束事件"))
}

fn receive<T>(receiver: &Receiver<T>) -> T {
    receiver.recv_timeout(TEST_WAIT).unwrap()
}

fn blocked_gateway(fake: &Fake, fault: Option<Fault>) -> (Fake, Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (exit_tx, exit_rx) = mpsc::channel();
    let exit_rx = Mutex::new(exit_rx);
    let mut fake = fake.clone();
    fake.call = Arc::new(move |token, emit, _| {
        assert_eq!(token, "synthetic-token");
        assert!(emit(Event::Started));
        entered_tx.send(()).unwrap();
        receive(&lock(&exit_rx));
        (Sample::default(), fault)
    });
    (fake, entered_rx, exit_tx)
}

#[test]
fn cs05_old_connections_hold_slots_until_gateway_exits() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
    ));
    let old = Uuid::new_v4();
    let new = Uuid::new_v4();
    let fake = Fake::new();
    let (first, first_entered, first_exit) = blocked_gateway(&fake, Some(Fault::Cancelled));
    let (second, second_entered, second_exit) = blocked_gateway(&fake, Some(Fault::Cancelled));
    let disconnected = AtomicBool::new(false);
    let cancelled = || disconnected.load(Ordering::Relaxed);
    thread::scope(|scope| {
        let first =
            scope.spawn(|| run(&node, old, &job(&config, TODAY, false), &first, &cancelled));
        let second =
            scope.spawn(|| run(&node, old, &job(&config, TODAY, false), &second, &cancelled));
        receive(&first_entered);
        receive(&second_entered);
        disconnected.store(true, Ordering::Relaxed);

        let advert = node.advert_with(new, &fake);
        assert_eq!(advert.capacity - advert.old_load, 0);
        assert_eq!(
            run(&node, new, &job(&config, TODAY, false), &fake, &|| false),
            Err(Fault::Busy)
        );

        first_exit.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Ok(Some(Fault::Cancelled)));
        let advert = node.advert_with(new, &fake);
        assert_eq!(advert.capacity - advert.old_load, 1);
        assert_eq!(
            run(&node, new, &job(&config, TODAY, false), &fake, &|| false),
            Ok(None)
        );
        assert_eq!(node.advert_with(new, &fake).old_load, 1);

        second_exit.send(()).unwrap();
        assert_eq!(second.join().unwrap(), Ok(Some(Fault::Cancelled)));
        let advert = node.advert_with(new, &fake);
        assert_eq!(advert.capacity - advert.old_load, 2);
    });
}

#[test]
fn cs06_late_401_reuses_same_result_even_with_unchanged_token_then_next_round_can_fail() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
    ));
    let generation = Uuid::new_v4();
    let rounds = Arc::new(AtomicUsize::new(0));
    let mut unauthenticated = Fake::new();
    let counter = Arc::clone(&rounds);
    unauthenticated.refresh = Arc::new(move |_| counter.fetch_add(1, Ordering::Relaxed) == 0);
    unauthenticated.call = Arc::new(|token, emit, _| {
        assert_eq!(token, "synthetic-token");
        assert!(emit(Event::Started));
        (Sample::default(), Some(Fault::Auth))
    });
    let (late, entered, exit) = blocked_gateway(&unauthenticated, Some(Fault::Auth));
    thread::scope(|scope| {
        let late = scope.spawn(|| {
            run(
                &node,
                generation,
                &job(&config, TODAY, false),
                &late,
                &|| false,
            )
        });
        receive(&entered);
        let first = job(&config, TODAY, false);
        assert_eq!(
            run(&node, generation, &first, &unauthenticated, &|| false),
            Ok(Some(Fault::Auth))
        );
        let mut retry = job(&config, TODAY, true);
        retry.request = first.request;
        assert_eq!(
            run(&node, generation, &retry, &unauthenticated, &|| false),
            Ok(Some(Fault::Auth))
        );
        exit.send(()).unwrap();
        assert_eq!(late.join().unwrap(), Ok(Some(Fault::Auth)));
    });
    assert_eq!(rounds.load(Ordering::Relaxed), 1);
    assert_eq!(
        run(
            &node,
            generation,
            &job(&config, TODAY, false),
            &unauthenticated,
            &|| false
        ),
        Ok(Some(Fault::RefreshFailed))
    );
    assert_eq!(rounds.load(Ordering::Relaxed), 2);
}

#[test]
fn cs06_retry_rereads_the_token_published_by_immediate_sync() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
    ));
    let generation = Uuid::new_v4();
    let mut fake = Fake::new();
    let store = Arc::clone(&fake.token);
    fake.refresh = Arc::new(move |_| {
        *lock(&store) = "synthetic-fresh".to_owned();
        true
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    fake.call = Arc::new(move |token, emit, _| {
        assert!(emit(Event::Started));
        if count.fetch_add(1, Ordering::Relaxed) == 0 {
            assert_eq!(token, "synthetic-token");
            (Sample::default(), Some(Fault::Auth))
        } else {
            assert_eq!(token, "synthetic-fresh");
            (
                Sample {
                    success: true,
                    ..Sample::default()
                },
                None,
            )
        }
    });
    let first = job(&config, TODAY, false);
    assert_eq!(
        run(&node, generation, &first, &fake, &|| false),
        Ok(Some(Fault::Auth))
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    // CS-14：在途请求保留原模型，只能由同一代次、同一请求消费一次重试资格。
    node.update(Config {
        model: "replacement".into(),
        models: vec!["replacement".into()],
        ..config.clone()
    });
    let mut retry = job(&config, TODAY, true);
    assert_eq!(
        run(&node, generation, &retry, &fake, &|| false),
        Err(Fault::UnknownModel)
    );
    retry.request = first.request;
    assert_eq!(run(&node, generation, &retry, &fake, &|| false), Ok(None));
    assert_eq!(
        run(&node, generation, &retry, &fake, &|| false),
        Err(Fault::UnknownModel)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[test]
fn cs06_cancelled_waiter_does_not_abandon_another_waiters_refresh() {
    let root = tempfile::tempdir().unwrap();
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config(None),
    ));
    let recovery = Arc::clone(&lock(&node.state).recovery);
    let (check_tx, check_rx) = mpsc::channel();
    let check_rx = Mutex::new(check_rx);
    let mut fake = Fake::new();
    fake.refresh = Arc::new(move |cancel| {
        receive(&lock(&check_rx));
        !cancel()
    });
    let first = recovery.join(&node, 0, &fake);
    let second = recovery.join(&node, 0, &fake);
    assert_eq!(
        first.wait(&|| true, Instant::now() + TEST_WAIT),
        Fault::Cancelled
    );
    check_tx.send(()).unwrap();
    assert_eq!(
        second.wait(&|| false, Instant::now() + TEST_WAIT),
        Fault::Auth
    );
}

#[test]
fn cs06_late_waiter_can_adopt_a_refresh_before_it_observes_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config(None),
    ));
    let recovery = Arc::clone(&lock(&node.state).recovery);
    let (started, ready) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let release = Mutex::new(release);
    let mut fake = Fake::new();
    fake.refresh = Arc::new(move |cancel| {
        started.send(()).unwrap();
        receive(&lock(&release));
        !cancel()
    });
    let first = recovery.join(&node, 0, &fake);
    receive(&ready);
    drop(first);
    let late = recovery.join(&node, 0, &fake);
    resume.send(()).unwrap();
    assert_eq!(
        late.wait(&|| false, Instant::now() + TEST_WAIT),
        Fault::Auth
    );
}

#[test]
fn cs06_refused_refresh_notification_cannot_start_recovery_after_commit() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
    ));
    let mut fake = Fake::new();
    fake.call = Arc::new(|_, emit, _| {
        assert!(emit(Event::Started));
        (Sample::default(), Some(Fault::Auth))
    });
    let generation = Uuid::new_v4();
    let mut refresh_notified = false;
    let result = node.execute(
        generation,
        &job(&config, TODAY, false),
        &mut |event| {
            if matches!(event, Event::Refreshing) {
                refresh_notified = true;
                false
            } else {
                true
            }
        },
        &|| false,
        &fake,
    );
    assert_eq!(result, Err(Fault::Cancelled));
    assert!(refresh_notified);
    assert!(!node.advert_with(generation, &fake).refreshing);
}

#[test]
fn cs17_quota_is_rechecked_on_retry_and_survives_restart_allowing_new_day() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let id = Uuid::new_v4();
    let node = Arc::new(Node::new(id, Arc::clone(&ledger), config.clone()));
    let generation = Uuid::new_v4();
    let fake = Fake::new();
    let (missing, entered, exit) = blocked_gateway(&fake, Some(Fault::Timeout));
    thread::scope(|scope| {
        let missing = scope.spawn(|| {
            run(
                &node,
                generation,
                &job(&config, TODAY, false),
                &missing,
                &|| false,
            )
        });
        receive(&entered);
        assert_eq!(
            run(
                &node,
                generation,
                &job(&config, TODAY, false),
                &fake,
                &|| false
            ),
            Ok(None)
        );
        node.update(Config {
            daily_limit: Some(10),
            ..config.clone()
        });
        let new = Uuid::new_v4();
        assert!(node.advert_with(new, &fake).limited);
        assert_eq!(
            run(&node, new, &job(&config, TODAY, true), &fake, &|| false),
            Err(Fault::Limited)
        );
        exit.send(()).unwrap();
        assert_eq!(missing.join().unwrap(), Ok(Some(Fault::Timeout)));
    });
    assert_eq!(ledger.today(TODAY).unwrap(), (10, true));
    node.update(Config {
        daily_limit: Some(11),
        ..config.clone()
    });
    assert_eq!(
        run(
            &node,
            generation,
            &job(&config, TODAY, true),
            &fake,
            &|| false
        ),
        Ok(None)
    );
    drop(node);
    drop(ledger);

    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let restarted = Arc::new(Node::new(
        id,
        ledger,
        Config {
            daily_limit: Some(11),
            ..config.clone()
        },
    ));
    assert!(restarted.advert_with(generation, &fake).limited);
    let tomorrow = Fake {
        now: fake.now + TimeDelta::days(1),
        ..fake
    };
    assert!(!restarted.advert_with(generation, &tomorrow).limited);
    assert_eq!(
        run(
            &restarted,
            generation,
            &job(&config, TOMORROW, false),
            &tomorrow,
            &|| false
        ),
        Ok(None)
    );
}

#[test]
fn cs17_inflight_usage_after_setting_limit_is_still_settled_on_attempt_day() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::clone(&ledger),
        config.clone(),
    ));
    let generation = Uuid::new_v4();
    let mut fake = Fake::new();
    fake.now += TimeDelta::hours(12) + TimeDelta::seconds(1);
    let callback_node = Arc::clone(&node);
    let callback_config = config.clone();
    fake.call = Arc::new(move |_, emit, _| {
        assert!(emit(Event::Started));
        callback_node.update(Config {
            daily_limit: Some(5),
            ..callback_config.clone()
        });
        for _ in 0..2 {
            assert!(emit(Event::Usage(Totals {
                input: 6,
                output: 4,
                total: 10
            })));
        }
        (
            Sample {
                success: true,
                ..Sample::default()
            },
            None,
        )
    });
    assert_eq!(
        run(
            &node,
            generation,
            &job(&config, TODAY, false),
            &fake,
            &|| false
        ),
        Ok(None)
    );
    assert_eq!(ledger.today(TODAY).unwrap(), (10, false));
    assert_eq!(ledger.today(TOMORROW).unwrap(), (0, false));
    assert_eq!(
        run(
            &node,
            generation,
            &job(&config, 20_261_214, false),
            &fake,
            &|| false
        ),
        Err(Fault::Offline)
    );
}
