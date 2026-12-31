#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};

use serde_json::json;

use super::{
    lock, thread, Arc, Catalog, Config, Duration, Event, Fault, Instant, Intake, Job, Ledger,
    Mutex, NaiveDate, NaiveDateTime, Node, Sample, Services, TimeDelta, Totals, Uuid, Value,
};

const TODAY: i32 = 20_261_215;
const TOMORROW: i32 = 20_261_216;
const TEST_WAIT: Duration = Duration::from_secs(3);

type Call = dyn Fn(&str, &mut dyn FnMut(Event) -> bool, &dyn Fn() -> bool) -> (Sample, Option<Fault>)
    + Send
    + Sync;
type Refresh = dyn Fn(&dyn Fn() -> bool) -> bool + Send + Sync;
type Probe = dyn Fn(&str, &str, &mut dyn FnMut(Event) -> bool, &dyn Fn() -> bool) -> Result<(), Fault>
    + Send
    + Sync;

#[derive(Clone)]
struct Fake {
    now: NaiveDateTime,
    elapsed: Arc<Mutex<TimeDelta>>,
    token: Arc<Mutex<String>>,
    call: Arc<Call>,
    probe: Arc<Probe>,
    probe_duration: Duration,
    refresh: Arc<Refresh>,
}

impl Fake {
    fn new() -> Self {
        Self {
            now: NaiveDate::from_ymd_opt(2026, 12, 15)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            elapsed: Arc::new(Mutex::new(TimeDelta::zero())),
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
            probe: Arc::new(|_, _, _, _| Ok(())),
            probe_duration: Duration::from_secs(45),
            refresh: Arc::new(|_| panic!("该路径不应刷新凭据")),
        }
    }
}

impl Services for Fake {
    fn now(&self) -> NaiveDateTime {
        self.now + *lock(&self.elapsed)
    }

    fn token(&self) -> Result<String, String> {
        Ok(lock(&self.token).clone())
    }

    fn refresh(&self, _: &Intake, _: Instant, cancel: &dyn Fn() -> bool) -> bool {
        (self.refresh)(cancel)
    }

    fn probe(
        &self,
        model: &str,
        token: &str,
        deadline: Instant,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault> {
        if Instant::now() + self.probe_duration >= deadline {
            return Err(Fault::Deadline);
        }
        (self.probe)(model, token, emit, cancel)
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

fn catalog(models: &[&str]) -> Arc<Catalog> {
    Arc::new(Catalog {
        serial: 1,
        models: models.iter().map(|id| (*id).into()).collect(),
        model: models[0].into(),
        versions: models
            .iter()
            .map(|id| ((*id).into(), Uuid::new_v4()))
            .collect(),
    })
}

fn verify(node: &Node, config: &Config, fake: &Fake) {
    node.catalog(catalog(&[&config.model]));
    assert_eq!(node.manual_with(&config.model, fake), Ok(()));
}

fn job(config: &Config, day: i32, retry: bool) -> Job {
    Job {
        request: Uuid::new_v4(),
        attempt: Uuid::new_v4(),
        day,
        proof: 0,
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
    let mut job = job.clone();
    if job.proof == 0 && !job.retry {
        job.proof = job.body["model"]
            .as_str()
            .and_then(|model| {
                node.report_with(generation, fake)
                    .proofs
                    .get(model)
                    .copied()
            })
            .unwrap_or_default();
    }
    node.execute(
        generation,
        &job,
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

#[test]
fn cs06_maintenance_refresh_pauses_new_work_without_revoking_inflight_proof() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let fake = Fake::new();
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    node.catalog(catalog(&[&config.model, "pending"]));
    node.manual_with(&config.model, &fake).unwrap();
    let generation = Uuid::new_v4();
    let mut request = job(&config, TODAY, false);
    request.proof = node.report_with(generation, &fake).proofs[&config.model];
    let (held, _) = node.acquire(generation, TODAY, &request, &config.model, &fake).unwrap();
    let round = node.intake.refresh();
    let report = node.report_with(generation, &fake);
    assert!(report.advert.refreshing && !report.advert.ready && node.refreshing());
    assert_eq!(run(&node, generation, &request, &fake, &|| false), Err(Fault::Busy));
    assert!(node.prepare_probe(Instant::now(), &fake).is_none());
    assert_eq!(node.active(), 1);
    node.intake.finish_refresh(&round, true, Instant::now());
    assert!(!node.refreshing());
    assert_eq!(node.report_with(generation, &fake).proofs[&config.model], request.proof);
    assert_eq!(run(&node, generation, &request, &fake, &|| false), Ok(None));
    drop(held);
    assert!(node.prepare_probe(Instant::now(), &fake).is_some());
}

#[test]
fn cs17_midnight_during_center_ack_rechecks_before_single_post() {
    for exhausted in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Ledger::open(root.path()).unwrap());
        let config = config(Some(10));
        let node = Arc::new(Node::new(
            Uuid::new_v4(), Arc::clone(&ledger), config.clone(), Intake::default(),
        ));
        let mut fake = Fake::new();
        fake.now += TimeDelta::hours(12) - TimeDelta::seconds(1);
        verify(&node, &config, &fake);
        let usage = Totals { input: 6, output: 4, total: 10 };
        if exhausted {
            ledger.local(Uuid::new_v4(), TOMORROW, Some(usage)).unwrap();
        }
        let posts = Arc::new(AtomicUsize::new(0));
        let sent = Arc::clone(&posts);
        let elapsed = Arc::clone(&fake.elapsed);
        fake.call = Arc::new(move |_, emit, _| {
            if !emit(Event::Started) {
                return (Sample::default(), Some(Fault::Cancelled));
            }
            sent.fetch_add(1, Ordering::Relaxed);
            *lock(&elapsed) += TimeDelta::days(1);
            assert!(emit(Event::Usage(usage)));
            (Sample::default(), None)
        });
        let generation = Uuid::new_v4();
        let mut request = job(&config, TODAY, false);
        request.proof = node.report_with(generation, &fake).proofs[&config.model];
        let mut days = Vec::new();
        let result = node.execute(generation, &request, &mut |event| {
            if let Event::StartedOn(day) = event {
                days.push(day);
                *lock(&fake.elapsed) += TimeDelta::seconds(2);
            }
            true
        }, &|| false, &fake);
        assert_eq!(posts.load(Ordering::Relaxed), usize::from(!exhausted));
        assert_eq!(result, if exhausted { Err(Fault::Limited) } else { Ok(()) });
        assert_eq!(days, if exhausted { vec![TODAY] } else { vec![TODAY, TOMORROW] });
        assert_eq!(ledger.today(TODAY).unwrap(), (0, false));
        assert_eq!(ledger.today(TOMORROW).unwrap(), (10, false));
    }
}

#[test]
fn cs04_cs10_startup_with_credentials_only_validates_when_sharing_is_enabled() {
    let root = tempfile::tempdir().unwrap();
    let disabled = Config::default();
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        disabled.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    let probes = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&probes);
    fake.probe = Arc::new(move |model, token, _, _| {
        lock(&seen).push((model.to_owned(), token.to_owned()));
        Ok(())
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    fake.call = Arc::new(move |_, _, _| {
        count.fetch_add(1, Ordering::Relaxed);
        (Sample::default(), Some(Fault::Forbidden))
    });
    let models = catalog(&["A"]);
    let now = Instant::now();
    let generation = Uuid::new_v4();

    node.catalog(Arc::clone(&models));
    assert!(node.prepare_probe(now, &fake).is_none());
    assert!(node.report_with(generation, &fake).advert.models.is_empty());
    assert!(lock(&probes).is_empty());
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    node.update(Config { sharing: true, ..disabled });
    node.catalog(models);
    let (task, token, today) = node.prepare_probe(Instant::now(), &fake).unwrap();
    task.run(&token, today, &fake);
    drop(task);
    assert_eq!(*lock(&probes), [("A".to_owned(), "synthetic-token".to_owned())]);
    assert_eq!(node.report_with(generation, &fake).advert.models, ["A"]);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[test]
fn cs14_unverified_claim_never_calls_business_gateway() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = Fake::new();
    let count = Arc::clone(&calls);
    fake.call = Arc::new(move |_, _, _| {
        count.fetch_add(1, Ordering::Relaxed);
        (Sample::default(), Some(Fault::Forbidden))
    });
    let _ = run(
        &node,
        Uuid::new_v4(),
        &job(&config, TODAY, false),
        &fake,
        &|| false,
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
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
fn cs14_catalog_generations_backoff_and_account_change_keep_only_current_proofs() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&attempts);
    fake.probe = Arc::new(move |model, token, _, _| {
        let mut seen = lock(&seen);
        seen.push((model.to_owned(), token.to_owned()));
        match model {
            "A" if seen.len() == 1 => Err(Fault::Timeout),
            "B" if token == "synthetic-token" => Err(Fault::Forbidden),
            _ => Ok(()),
        }
    });
    let initial = catalog(&["A", "B"]);
    node.catalog(Arc::clone(&initial));
    let now = Instant::now();
    let generation = Uuid::new_v4();
    let auto = |now| {
        let (task, token, today) = node.prepare_probe(now, &fake).unwrap();
        task.run(&token, today, &fake);
    };
    auto(now);
    assert!(node.states()["A"].starts_with("暂未通过"));
    auto(now);
    assert!(node.states()["B"].starts_with("未通过"));
    assert!(node.prepare_probe(now, &fake).is_none());
    let later = now + Duration::from_secs(10);
    auto(later);
    let first = node.report_with(generation, &fake);
    assert_eq!(first.advert.models, ["A"]);
    let first_proof = first.proofs["A"];

    let mut reordered = (*initial).clone();
    reordered.models.reverse();
    reordered.model = "B".into();
    node.catalog(Arc::new(reordered));
    assert!(node.prepare_probe(later, &fake).is_none());
    let reconnected = node.report_with(Uuid::new_v4(), &fake);
    assert_eq!(reconnected.revision, first.revision);
    assert_eq!(reconnected.proofs["A"], first_proof);

    let mut added = (*initial).clone();
    added.models.push("C".into());
    added.versions.insert("C".into(), Uuid::new_v4());
    node.catalog(Arc::new(added));
    auto(later);
    assert_eq!(
        node.report_with(generation, &fake).advert.models,
        ["A", "C"]
    );

    *lock(&fake.token) = "synthetic-other".into();
    let mut request = job(&config, TODAY, false);
    request.body["model"] = json!("A");
    assert_eq!(
        run(&node, generation, &request, &fake, &|| false),
        Err(Fault::Busy)
    );
    assert!(node.report_with(generation, &fake).advert.models.is_empty());
    auto(later);
    let report = node.report_with(generation, &fake);
    assert_eq!(report.advert.models, ["A"]);
    assert!(report.proofs["A"] > first_proof);
    assert_eq!(
        *lock(&attempts),
        [
            ("A".to_owned(), "synthetic-token".to_owned()),
            ("B".to_owned(), "synthetic-token".to_owned()),
            ("A".to_owned(), "synthetic-token".to_owned()),
            ("C".to_owned(), "synthetic-token".to_owned()),
            ("A".to_owned(), "synthetic-other".to_owned()),
        ]
    );
}

#[test]
fn cs18_manual_can_test_cached_model_without_catalog_but_cancels_on_stop() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    let (started, running) = mpsc::channel();
    let (stop, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    fake.probe = Arc::new(move |model, _, _, cancel| {
        assert_eq!(model, "cached");
        started.send(()).unwrap();
        receive(&lock(&resume));
        assert!(cancel());
        Err(Fault::Cancelled)
    });
    thread::scope(|scope| {
        let probe = scope.spawn(|| node.manual_with("cached", &fake));
        receive(&running);
        node.update(Config {
            sharing: false,
            ..config
        });
        stop.send(()).unwrap();
        assert_eq!(probe.join().unwrap(), Err(Fault::Cancelled));
    });
    assert!(node
        .report_with(Uuid::nil(), &fake)
        .advert
        .models
        .is_empty());
    assert_eq!(node.manual_with("cached", &fake), Err(Fault::Offline));
}

#[test]
fn cs14_job_queued_before_reverification_cannot_use_new_account() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let fake = Fake::new();
    let generation = Uuid::new_v4();
    verify(&node, &config, &fake);
    let mut request = job(&config, TODAY, false);
    request.proof = node.report_with(generation, &fake).proofs[&config.model];
    *lock(&fake.token) = "synthetic-other".into();
    node.manual_with(&config.model, &fake).unwrap();
    assert_eq!(
        node.execute(
            generation,
            &request,
            &mut |_| panic!("旧账号的请求不应发到网关"),
            &|| false,
            &fake
        ),
        Err(Fault::Busy)
    );
    let new_proof = node.report_with(generation, &fake).proofs[&config.model];
    assert_ne!(request.proof, new_proof);
    let mut request = job(&config, TODAY, false);
    request.proof = new_proof;
    assert_eq!(run(&node, generation, &request, &fake, &|| false), Ok(None));
}

#[test]
fn cs14_removal_manual_supersession_and_disabling_cancel_automatic_verification() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let fake = Fake::new();
    let original = catalog(&["A"]);
    node.catalog(Arc::clone(&original));
    let now = Instant::now();
    let (old, token, today) = node.prepare_probe(now, &fake).unwrap();
    node.catalog(catalog(&["B"]));
    node.catalog(catalog(&["A"]));
    assert!(node.prepare_probe(now, &fake).is_none());
    let mut stale = fake.clone();
    stale.probe = Arc::new(|model, _, _, cancel| {
        assert_eq!(model, "A");
        assert!(cancel());
        Ok(()) // uncooperative gateway cannot restore an obsolete version
    });
    old.run(&token, today, &stale);
    drop(old);
    assert!(node
        .report_with(Uuid::nil(), &fake)
        .advert
        .models
        .is_empty());

    let (competing, token, today) = node.prepare_probe(now, &fake).unwrap();
    assert_eq!(node.manual_with("A", &fake), Ok(()));
    assert_eq!(node.report_with(Uuid::nil(), &fake).advert.models, ["A"]);
    competing.run(&token, today, &stale);
    drop(competing);

    let mut newer = catalog(&["A", "B"]);
    Arc::make_mut(&mut newer)
        .versions
        .insert("A".into(), original.versions["A"]);
    node.catalog(newer);
    let (old, token, today) = node.prepare_probe(now, &fake).unwrap();
    node.update(Config {
        sharing: false,
        ..config
    });
    let mut stopped = fake.clone();
    stopped.probe = Arc::new(|model, _, _, cancel| {
        assert_eq!(model, "A");
        assert!(cancel());
        Err(Fault::Cancelled)
    });
    old.run(&token, today, &stopped);
    drop(old);
    assert!(node.idle());
    assert!(node.states().is_empty());
    assert!(node.prepare_probe(now, &fake).is_none());
}

#[test]
fn cs14_business_denial_revokes_only_its_proof_before_completion() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    node.catalog(catalog(&["A", "B"]));
    node.manual_with("A", &fake).unwrap();
    node.manual_with("B", &fake).unwrap();
    let generation = Uuid::new_v4();
    let first = node.report_with(generation, &fake);
    let mut request = job(&config, TODAY, false);
    request.body["model"] = json!("A");
    for fault in [Fault::Forbidden, Fault::UnknownModel] {
        request.proof = node.report_with(generation, &fake).proofs["A"];
        fake.call = Arc::new(move |_, emit, _| {
            assert!(emit(Event::Started));
            (Sample::default(), Some(fault))
        });
        let mut revoked = false;
        node.execute(
            generation,
            &request,
            &mut |event| {
                if let Event::Finished(_, Some(actual)) = event {
                    assert_eq!(actual, fault);
                    let report = node.report_with(generation, &fake);
                    assert_eq!(report.advert.models, ["B"]);
                    assert_eq!(report.proofs["B"], first.proofs["B"]);
                    revoked = true;
                }
                true
            },
            &|| false,
            &fake,
        )
        .unwrap();
        assert!(revoked);
        assert_eq!(
            run(&node, generation, &request, &fake, &|| false),
            Err(Fault::Busy)
        );
        assert!(node
            .prepare_probe(Instant::now() + Duration::from_secs(60), &fake)
            .is_none());
        node.manual_with("A", &fake).unwrap();
        assert!(node.report_with(generation, &fake).proofs["A"] > first.proofs["A"]);
    }
}

#[test]
fn cs14_late_business_denial_does_not_cancel_new_directory_or_account_proof() {
    for change_account in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let config = config(None);
        let intake = Intake::default();
        let node = Arc::new(Node::new(
            Uuid::new_v4(),
            Arc::new(Ledger::open(root.path()).unwrap()),
            config.clone(),
            intake,
        ));
        let fake = Fake::new();
        let generation = Uuid::new_v4();
        verify(&node, &config, &fake);
        let original = node.report_with(generation, &fake).proofs[&config.model];
        let (old_gateway, old_started, old_finish) = blocked_gateway(&fake, Some(Fault::Forbidden));
        let mut checking = fake.clone();
        let (started, entered) = mpsc::channel();
        let (finish, release) = mpsc::channel();
        let release = Mutex::new(release);
        checking.probe = Arc::new(move |_, _, _, _| {
            started.send(()).unwrap();
            receive(&lock(&release));
            Ok(())
        });
        thread::scope(|scope| {
            let mut request = job(&config, TODAY, false);
            request.proof = original;
            let node_ref = &node;
            let old = scope.spawn(move || {
                run(node_ref, generation, &request, &old_gateway, &|| false)
            });
            receive(&old_started);
            if change_account {
                *lock(&fake.token) = "synthetic-next-account".into();
            } else {
                node.catalog(catalog(&["other"]));
                node.catalog(catalog(&[&config.model]));
            }
            let new = scope.spawn(|| node.manual_with(&config.model, &checking));
            receive(&entered);
            old_finish.send(()).unwrap();
            let old_result = old.join().unwrap();
            finish.send(()).unwrap();
            assert_eq!(old_result, Ok(Some(Fault::Forbidden)));
            assert_eq!(new.join().unwrap(), Ok(()));
        });
        assert!(node.report_with(generation, &fake).proofs[&config.model] > original);
        assert_eq!(
            run(&node, generation, &job(&config, TODAY, false), &fake, &|| false),
            Ok(None)
        );
    }
}

#[test]
fn cs14_queued_auth_recheck_still_cools_down_after_refresh_window() {
    let root = tempfile::tempdir().unwrap();
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config(None),
        Intake::default(),
    ));
    node.catalog(catalog(&["A", "B"]));
    let mut fake = Fake::new();
    fake.probe = Arc::new(|model, _, _, _| {
        if model == "A" { Ok(()) } else { Err(Fault::Auth) }
    });
    let counter = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&counter);
    let credential = Arc::clone(&fake.token);
    fake.refresh = Arc::new(move |_| {
        calls.fetch_add(1, Ordering::Relaxed);
        *lock(&credential) = "renewed-once".into();
        true
    });
    for _ in 0..3 {
        let (task, token, today) = node.prepare_probe(Instant::now(), &fake).unwrap();
        task.run(&token, today, &fake);
    }
    assert_eq!(node.report_with(Uuid::nil(), &fake).advert.models, ["A"]);
    let (task, token, today) = node
        .prepare_probe(Instant::now() + Duration::from_secs(61), &fake)
        .unwrap();
    task.run(&token, today, &fake);
    drop(task);
    assert_eq!(counter.load(Ordering::Relaxed), 1);
    assert!(node.prepare_probe(Instant::now(), &fake).is_none());
    assert!(node.prepare_probe(Instant::now() + Duration::from_secs(61), &fake).is_some());
}

#[test]
fn automatic_auth_reloads_credentials_but_manual_auth_never_refreshes() {
    let root = tempfile::tempdir().unwrap();
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config(None),
        Intake::default(),
    ));
    node.catalog(catalog(&["A"]));
    let mut fake = Fake::new();
    fake.probe = Arc::new(|_, token, _, _| {
        if token == "renewed" { Ok(()) } else { Err(Fault::Auth) }
    });
    assert_eq!(node.manual_with("A", &fake), Err(Fault::Auth));
    let replacement = catalog(&["B"]);
    node.catalog(replacement);
    let token = Arc::clone(&fake.token);
    fake.refresh = Arc::new(move |_| {
        *lock(&token) = "renewed".into();
        true
    });
    for _ in 0..2 {
        let (task, token, today) = node.prepare_probe(Instant::now(), &fake).unwrap();
        task.run(&token, today, &fake);
    }
    assert_eq!(node.report_with(Uuid::new_v4(), &fake).advert.models, ["B"]);
}

#[test]
fn failed_refresh_and_repeated_automatic_auth_back_off_without_a_command_loop() {
    for refreshed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let node = Arc::new(Node::new(
            Uuid::new_v4(),
            Arc::new(Ledger::open(root.path()).unwrap()),
            config(None),
            Intake::default(),
        ));
        node.catalog(catalog(&["A"]));
        let mut fake = Fake::new();
        fake.probe = Arc::new(|_, _, _, _| Err(Fault::Auth));
        let count = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&count);
        fake.refresh = Arc::new(move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            refreshed
        });
        for _ in 0..=usize::from(refreshed) {
            let (task, token, today) = node.prepare_probe(Instant::now(), &fake).unwrap();
            task.run(&token, today, &fake);
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(node.prepare_probe(Instant::now(), &fake).is_none());
        assert!(node.prepare_probe(Instant::now() + Duration::from_secs(61), &fake).is_some());
    }
}

#[test]
fn cs17_automatic_uses_one_slot_and_local_quota_but_manual_does_not_settle() {
    let root = tempfile::tempdir().unwrap();
    let config = Config {
        capacity: 1,
        ..config(Some(25))
    };
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::clone(&ledger),
        config.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    fake.probe = Arc::new(|_, _, emit, _| {
        assert!(emit(Event::Started));
        assert!(emit(Event::Usage(Totals {
            input: 2,
            output: 3,
            total: 5
        })));
        Ok(())
    });
    fake.call = Arc::new(|_, emit, _| {
        assert!(emit(Event::Started));
        assert!(emit(Event::Usage(Totals {
            input: 10,
            output: 10,
            total: 20
        })));
        (
            Sample {
                success: true,
                ..Sample::default()
            },
            None,
        )
    });
    node.catalog(catalog(&["A", "B", "C"]));
    let generation = Uuid::new_v4();
    let mut request = job(&config, TODAY, false);
    request.body["model"] = json!("A");
    node.manual_with("A", &fake).unwrap();
    assert_eq!(ledger.today(TODAY).unwrap(), (0, false));
    let now = Instant::now();
    let (task, token, today) = node.prepare_probe(now, &fake).unwrap();
    assert_eq!(task.ticket.model, "B");
    assert!(node.prepare_probe(now, &fake).is_none());
    assert_eq!(node.report_with(generation, &fake).advert.old_load, 1);
    assert_eq!(
        run(&node, generation, &request, &fake, &|| false),
        Err(Fault::Busy)
    );
    task.run(&token, today, &fake);
    drop(task);
    assert_eq!(run(&node, generation, &request, &fake, &|| false), Ok(None));
    assert_eq!(ledger.today(TODAY).unwrap(), (25, false));
    assert!(node.report_with(generation, &fake).advert.limited);
    assert!(node.prepare_probe(now, &fake).is_none());
    node.manual_with("C", &fake).unwrap();
    assert_eq!(ledger.today(TODAY).unwrap(), (25, false));
}

#[test]
fn cs05_old_connections_hold_slots_until_gateway_exits() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let old = Uuid::new_v4();
    let new = Uuid::new_v4();
    let fake = Fake::new();
    verify(&node, &config, &fake);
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

        let advert = node.report_with(new, &fake).advert;
        assert_eq!(advert.capacity - advert.old_load, 0);
        assert_eq!(
            run(&node, new, &job(&config, TODAY, false), &fake, &|| false),
            Err(Fault::Busy)
        );

        first_exit.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Ok(Some(Fault::Cancelled)));
        let advert = node.report_with(new, &fake).advert;
        assert_eq!(advert.capacity - advert.old_load, 1);
        assert_eq!(
            run(&node, new, &job(&config, TODAY, false), &fake, &|| false),
            Ok(None)
        );
        assert_eq!(node.report_with(new, &fake).advert.old_load, 1);

        second_exit.send(()).unwrap();
        assert_eq!(second.join().unwrap(), Ok(Some(Fault::Cancelled)));
        let advert = node.report_with(new, &fake).advert;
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
        Intake::default(),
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
    verify(&node, &config, &unauthenticated);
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
        retry.proof = node.report_with(generation, &unauthenticated).proofs[&config.model];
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
        Intake::default(),
    ));
    let generation = Uuid::new_v4();
    let mut fake = Fake::new();
    verify(&node, &config, &fake);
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
    let proof = node.report_with(generation, &fake).proofs[&config.model];
    assert_eq!(
        run(&node, generation, &first, &fake, &|| false),
        Ok(Some(Fault::Auth))
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    // CS-14：在途请求保留原模型，只能由同一代次、同一请求消费一次重试资格。
    node.catalog(catalog(&["replacement"]));
    let mut retry = job(&config, TODAY, true);
    retry.proof = proof;
    assert_eq!(
        run(&node, generation, &retry, &fake, &|| false),
        Err(Fault::Busy)
    );
    retry.request = first.request;
    assert_eq!(run(&node, generation, &retry, &fake, &|| false), Ok(None));
    assert_eq!(
        run(&node, generation, &retry, &fake, &|| false),
        Err(Fault::Busy)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[test]
fn cs06_model_rejection_during_refresh_prevents_retry_with_revoked_proof() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let generation = Uuid::new_v4();
    let mut fake = Fake::new();
    verify(&node, &config, &fake);
    let (refresh_started, refreshing) = mpsc::channel();
    let (refreshed, refresh_exit) = mpsc::channel();
    let refresh_exit = Mutex::new(refresh_exit);
    fake.refresh = Arc::new(move |_| {
        refresh_started.send(()).unwrap();
        receive(&lock(&refresh_exit));
        true
    });
    let (auth, auth_entered, auth_exit) = blocked_gateway(&fake, Some(Fault::Auth));
    let (denied, denied_entered, denied_exit) = blocked_gateway(&fake, Some(Fault::Forbidden));
    let first = job(&config, TODAY, false);
    let proof = node.report_with(generation, &fake).proofs[&config.model];
    thread::scope(|scope| {
        let auth = scope.spawn(|| run(&node, generation, &first, &auth, &|| false));
        let denied = scope.spawn(|| {
            run(
                &node,
                generation,
                &job(&config, TODAY, false),
                &denied,
                &|| false,
            )
        });
        receive(&auth_entered);
        receive(&denied_entered);
        auth_exit.send(()).unwrap();
        receive(&refreshing);
        denied_exit.send(()).unwrap();
        assert_eq!(denied.join().unwrap(), Ok(Some(Fault::Forbidden)));
        refreshed.send(()).unwrap();
        let outcome = auth.join().unwrap();
        assert!(matches!(
            outcome,
            Ok(Some(Fault::Auth | Fault::RefreshFailed))
        ));
    });

    let mut retry = job(&config, TODAY, true);
    retry.proof = proof;
    retry.request = first.request;
    assert_eq!(
        run(&node, generation, &retry, &fake, &|| false),
        Err(Fault::Busy)
    );
    assert_eq!(node.active(), 0);
}

#[test]
fn cs06_successful_refresh_keeps_slot_for_retry_before_next_probe() {
    let root = tempfile::tempdir().unwrap();
    let config = Config {
        capacity: 1,
        ..config(None)
    };
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    node.catalog(catalog(&[&config.model, "B"]));
    node.manual_with(&config.model, &fake).unwrap();
    fake.refresh = Arc::new(|_| true);
    let mut unauthenticated = fake.clone();
    unauthenticated.call = Arc::new(|_, emit, _| {
        assert!(emit(Event::Started));
        (Sample::default(), Some(Fault::Auth))
    });
    let generation = Uuid::new_v4();
    let job1 = job(&config, TODAY, false);
    assert_eq!(
        run(&node, generation, &job1, &unauthenticated, &|| false),
        Ok(Some(Fault::Auth))
    );
    assert!(node.prepare_probe(Instant::now(), &fake).is_none());
    let mut retry = job(&config, TODAY, true);
    retry.proof = node.report_with(generation, &fake).proofs[&config.model];
    retry.request = job1.request;
    assert_eq!(run(&node, generation, &retry, &fake, &|| false), Ok(None));
    let (task, token, today) = node.prepare_probe(Instant::now(), &fake).unwrap();
    assert_eq!(task.ticket.model, "B");
    task.run(&token, today, &fake);
}

#[test]
fn cs06_cancelled_waiter_does_not_abandon_another_waiters_refresh() {
    let root = tempfile::tempdir().unwrap();
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config(None),
        Intake::default(),
    ));
    let recovery = Arc::clone(&lock(&node.state).recovery);
    let (check_tx, check_rx) = mpsc::channel();
    let check_rx = Mutex::new(check_rx);
    let mut fake = Fake::new();
    fake.refresh = Arc::new(move |cancel| {
        receive(&lock(&check_rx));
        !cancel()
    });
    let identity = {
        let mut state = lock(&node.state);
        state.credential(&fake).unwrap();
        state.validation.identity
    };
    let first = recovery.join(&node, 0, identity, Instant::now(), &fake).unwrap();
    let second = recovery.join(&node, 0, identity, Instant::now(), &fake).unwrap();
    assert_eq!(
        first.wait(&|| true, Instant::now() + TEST_WAIT),
        Err(Fault::Cancelled)
    );
    check_tx.send(()).unwrap();
    assert!(second.wait(&|| false, Instant::now() + TEST_WAIT).is_ok());
}

#[test]
fn cs06_late_waiter_can_adopt_a_refresh_before_it_observes_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config(None),
        Intake::default(),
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
    let identity = {
        let mut state = lock(&node.state);
        state.credential(&fake).unwrap();
        state.validation.identity
    };
    let first = recovery.join(&node, 0, identity, Instant::now(), &fake).unwrap();
    receive(&ready);
    drop(first);
    let late = recovery.join(&node, 0, identity, Instant::now(), &fake).unwrap();
    resume.send(()).unwrap();
    assert!(late.wait(&|| false, Instant::now() + TEST_WAIT).is_ok());
}

#[test]
fn cs06_refused_refresh_notification_cannot_start_recovery_after_commit() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    fake.call = Arc::new(|_, emit, _| {
        assert!(emit(Event::Started));
        (Sample::default(), Some(Fault::Auth))
    });
    let generation = Uuid::new_v4();
    verify(&node, &config, &fake);
    let mut refresh_notified = false;
    let mut request = job(&config, TODAY, false);
    request.proof = node.report_with(generation, &fake).proofs[&config.model];
    let result = node.execute(
        generation,
        &request,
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
    assert!(!node.report_with(generation, &fake).advert.refreshing);
}

#[test]
fn cs17_quota_is_rechecked_on_retry_and_survives_restart_allowing_new_day() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let id = Uuid::new_v4();
    let node = Arc::new(Node::new(
        id,
        Arc::clone(&ledger),
        config.clone(),
        Intake::default(),
    ));
    let generation = Uuid::new_v4();
    let fake = Fake::new();
    verify(&node, &config, &fake);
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
        assert!(node.report_with(new, &fake).advert.limited);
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
            &job(&config, TODAY, false),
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
        Intake::default(),
    ));
    assert!(restarted.report_with(generation, &fake).advert.limited);
    let tomorrow = Fake {
        now: fake.now + TimeDelta::days(1),
        ..fake
    };
    assert!(!restarted.report_with(generation, &tomorrow).advert.limited);
    verify(&restarted, &config, &tomorrow);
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
fn cancellation_before_gateway_start_never_creates_a_usage_entry_or_holds_capacity() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let config = config(Some(100));
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::clone(&ledger),
        config.clone(),
        Intake::default(),
    ));
    let generation = Uuid::new_v4();
    let mut fake = Fake::new();
    verify(&node, &config, &fake);
    fake.call = Arc::new(|_, _, _| panic!("rejected attempt must not call the gateway"));
    let mut request = job(&config, TODAY, false);
    request.remaining_ms = 0;
    assert_eq!(
        run(&node, generation, &request, &fake, &|| true),
        Err(Fault::Deadline)
    );

    request.remaining_ms = 10_000;
    assert_eq!(
        run(&node, generation, &request, &fake, &|| true),
        Err(Fault::Cancelled)
    );
    // The first check passes; cancellation is then observed after acquiring a permit.
    let checked = std::cell::Cell::new(false);
    assert_eq!(
        run(&node, generation, &request, &fake, &|| checked.replace(true)),
        Err(Fault::Cancelled)
    );
    assert!(node.idle());
    assert_eq!(ledger.today(TODAY).unwrap(), (0, false));

    request.body = json!({"model": 42});
    assert_eq!(
        run(&node, generation, &request, &fake, &|| false),
        Err(Fault::Invalid)
    );
    request = job(&config, TODAY, false);
    node.update(Config {
        sharing: false,
        ..config.clone()
    });
    assert_eq!(
        run(&node, generation, &request, &fake, &|| false),
        Err(Fault::Offline)
    );
    assert_eq!(node.manual_with(&config.model, &fake), Err(Fault::Offline));
    assert!(node.prepare_probe(Instant::now(), &fake).is_none());
}

#[test]
fn a_discarded_automatic_probe_releases_capacity_and_respects_server_retry() {
    use jchtools_foundation::app_exit::Phase;

    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    node.catalog(catalog(&[&config.model]));
    assert!(node.intake.phase(Phase::Prepare).is_empty());
    assert!(node.prepare_probe(Instant::now(), &fake).is_none());
    assert!(node.idle());
    assert!(node.intake.phase(Phase::Cancel).is_empty());

    // The cached credential is present when work is admitted after reopening intake.
    let (task, _, _) = node.prepare_probe(Instant::now(), &fake).unwrap();
    assert_eq!(node.active(), 1);
    assert!(!node.intake.idle());
    drop(task);
    assert!(node.idle() && node.intake.idle());
    assert!(node.states()[&config.model].contains(Fault::Offline.message()));
    assert!(node.prepare_probe(Instant::now(), &fake).is_none());

    fake.probe = Arc::new(|_, _, _, _| Err(Fault::Rate(Some(60))));
    let earliest = Instant::now();
    assert_eq!(
        node.manual_with(&config.model, &fake),
        Err(Fault::Rate(Some(60)))
    );
    assert!(node
        .prepare_probe(earliest + Duration::from_secs(30), &fake)
        .is_none());
    assert!(node
        .prepare_probe(Instant::now() + Duration::from_secs(60), &fake)
        .is_some());
}

#[test]
fn changed_or_invalid_credential_cannot_publish_a_manual_probe() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let mut fake = Fake::new();
    node.catalog(catalog(&[&config.model]));
    let token = Arc::clone(&fake.token);
    fake.probe = Arc::new(move |_, _, _, _| {
        *lock(&token) = "changed\ninvalid".to_owned();
        Ok(())
    });
    assert_eq!(node.manual_with(&config.model, &fake), Err(Fault::Cancelled));
    let generation = Uuid::new_v4();
    let report = node.report_with(generation, &fake);
    assert!(!report.advert.ready);
    assert!(!report.proofs.contains_key(&config.model));
    assert_eq!(
        node.manual_with(&config.model, &fake),
        Err(Fault::NoCredential)
    );
    assert!(node.prepare_probe(Instant::now(), &fake).is_none());
    assert!(node.idle());
}

#[test]
fn auth_cancellation_and_undelivered_handoff_never_leak_a_retry_slot() {
    let root = tempfile::tempdir().unwrap();
    let config = config(None);
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::new(Ledger::open(root.path()).unwrap()),
        config.clone(),
        Intake::default(),
    ));
    let generation = Uuid::new_v4();
    let mut fake = Fake::new();
    verify(&node, &config, &fake);
    let mut request = job(&config, TODAY, false);
    request.proof = node.report_with(generation, &fake).proofs[&config.model];
    fake.call = Arc::new(|_, emit, _| {
        assert!(emit(Event::Started));
        (Sample::default(), Some(Fault::Auth))
    });
    let stop = std::cell::Cell::new(false);
    let mut finished = None;
    assert_eq!(
        node.execute(
            generation,
            &request,
            &mut |event| {
                match event {
                    Event::Refreshing => stop.set(true),
                    Event::Finished(_, fault) => finished = fault,
                    _ => (),
                }
                true
            },
            &|| stop.get(),
            &fake,
        ),
        Ok(())
    );
    assert_eq!(finished, Some(Fault::Cancelled));
    assert_eq!(node.active(), 0);

    fake.refresh = Arc::new(|_| true);
    let mut reserved = false;
    assert_eq!(
        node.execute(
            generation,
            &request,
            &mut |event| {
                if let Event::Finished(_, fault) = event {
                    assert_eq!(fault, Some(Fault::Auth));
                    reserved = node.active() == 1;
                    return false;
                }
                true
            },
            &|| false,
            &fake,
        ),
        Err(Fault::Cancelled)
    );
    assert!(reserved);
    assert_eq!(node.active(), 0);
    request.retry = true;
    assert_eq!(
        run(&node, generation, &request, &fake, &|| false),
        Err(Fault::Busy)
    );

    request.retry = false;
    let endpoint = node.endpoint(generation);
    assert_eq!(
        run(&node, generation, &request, &fake, &|| false),
        Ok(Some(Fault::Auth))
    );
    assert_eq!(node.active(), 1);
    drop(endpoint);
    assert_eq!(node.active(), 0);
    request.retry = true;
    assert_eq!(
        run(&node, generation, &request, &fake, &|| false),
        Err(Fault::Busy)
    );
}

#[test]
fn cs17_midnight_crossing_uses_the_same_attempt_day_for_quota_and_settlement() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let config = config(Some(10));
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::clone(&ledger),
        config.clone(),
        Intake::default(),
    ));
    let generation = Uuid::new_v4();
    let mut fake = Fake::new();
    fake.now += TimeDelta::hours(12) + TimeDelta::minutes(2);
    verify(&node, &config, &fake);
    ledger
        .local(
            Uuid::new_v4(),
            TOMORROW,
            Some(Totals {
                input: 6,
                output: 4,
                total: 10,
            }),
        )
        .unwrap();
    assert_eq!(
        run(
            &node,
            generation,
            &job(&config, TODAY, false),
            &fake,
            &|| false
        ),
        Err(Fault::Limited)
    );
    assert_eq!(ledger.today(TODAY).unwrap(), (0, false));
    assert_eq!(ledger.today(TOMORROW).unwrap(), (10, false));

    node.update(Config {
        daily_limit: Some(30),
        ..config.clone()
    });
    fake.now += TimeDelta::seconds(179);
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
    fake.now += TimeDelta::seconds(1);
    assert_eq!(
        run(
            &node,
            generation,
            &job(&config, TODAY, false),
            &fake,
            &|| false
        ),
        Err(Fault::Offline)
    );
    assert_eq!(ledger.today(TODAY).unwrap(), (0, false));
    assert_eq!(ledger.today(TOMORROW).unwrap(), (20, false));
}

#[test]
fn cs17_gateway_start_rechecks_quota_and_pins_the_send_day_for_jobs_and_probes() {
    for automatic in [false, true] {
        for (connect_crosses_midnight, exhausted) in [(true, false), (true, true), (false, false)] {
            let root = tempfile::tempdir().unwrap();
            let ledger = Arc::new(Ledger::open(root.path()).unwrap());
            let config = config(Some(10));
            let node = Arc::new(Node::new(
                Uuid::new_v4(),
                Arc::clone(&ledger),
                config.clone(),
                Intake::default(),
            ));
            let mut fake = Fake::new();
            fake.now += TimeDelta::hours(12) - TimeDelta::seconds(1);
            let usage = Totals {
                input: 6,
                output: 4,
                total: 10,
            };
            if exhausted {
                ledger.local(Uuid::new_v4(), TOMORROW, Some(usage)).unwrap();
            }
            let elapsed = Arc::clone(&fake.elapsed);
            let exchange = move |emit: &mut dyn FnMut(Event) -> bool| {
                if connect_crosses_midnight {
                    *lock(&elapsed) += TimeDelta::seconds(2);
                }
                let admitted = emit(Event::Started);
                assert_eq!(admitted, !exhausted);
                if !admitted {
                    return Err(Fault::Cancelled);
                }
                *lock(&elapsed) += TimeDelta::seconds(2);
                assert!(emit(Event::Usage(usage)));
                Ok(())
            };
            if automatic {
                node.catalog(catalog(&[&config.model]));
                fake.probe = Arc::new(move |_, _, emit, _| exchange(emit));
                let (task, token, day) = node.prepare_probe(Instant::now(), &fake).unwrap();
                task.run(&token, day, &fake);
                drop(task);
                assert_eq!(node.states()[&config.model] == "可用", !exhausted);
                if exhausted {
                    node.update(Config {
                        daily_limit: None,
                        ..config.clone()
                    });
                    assert!(node.prepare_probe(Instant::now(), &fake).is_some());
                }
            } else {
                verify(&node, &config, &fake);
                fake.call = Arc::new(move |_, emit, _| (Sample::default(), exchange(emit).err()));
                let mut request = job(&config, TODAY, false);
                let generation = Uuid::new_v4();
                request.proof = node.report_with(generation, &fake).proofs[&config.model];
                let mut started = None;
                let result = node.execute(
                    generation,
                    &request,
                    &mut |event| {
                        if let Event::StartedOn(day) = event {
                            started = Some(day);
                        }
                        true
                    },
                    &|| false,
                    &fake,
                );
                assert_eq!(
                    result,
                    if exhausted {
                        Err(Fault::Limited)
                    } else {
                        Ok(())
                    }
                );
                let day = if connect_crosses_midnight {
                    TOMORROW
                } else {
                    TODAY
                };
                assert_eq!(started, (!exhausted).then_some(day));
            }
            let (charged, empty) = if connect_crosses_midnight {
                (TOMORROW, TODAY)
            } else {
                (TODAY, TOMORROW)
            };
            assert_eq!(ledger.today(charged).unwrap(), (10, false));
            assert_eq!(ledger.today(empty).unwrap(), (0, false));
        }
    }
}

#[test]
fn cs17_failed_usage_blocks_unlimited_jobs_and_probes_until_automatic_replay() {
    for initial in [None, Some(100)] {
        let root = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Ledger::open(root.path()).unwrap());
        let cfg = config(initial);
        let node = Arc::new(Node::new(
            Uuid::new_v4(), ledger.clone(), cfg.clone(), Intake::default(),
        ));
        let fake = Fake::new();
        let generation = Uuid::new_v4();
        node.catalog(catalog(&[&cfg.model, "B"]));
        node.manual_with(&cfg.model, &fake).unwrap();
        let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_total BEFORE UPDATE OF total ON local_attempts
             BEGIN SELECT RAISE(ABORT, '拒绝结算'); END;",
        ).unwrap();
        let request = job(&cfg, TODAY, false);
        assert_eq!(run(&node, generation, &request, &fake, &|| false), Ok(None));
        node.update(config(None));
        assert!(!node.report_with(generation, &fake).advert.ready);
        assert_eq!(
            run(&node, generation, &job(&cfg, TODAY, false), &fake, &|| false),
            Err(Fault::Offline)
        );
        assert!(node.prepare_probe(Instant::now(), &fake).is_none());
        ledger.retry_local(TODAY);
        assert_eq!(ledger.today(TODAY).unwrap(), (0, true));
        db.execute_batch("DROP TRIGGER reject_total").unwrap();
        ledger.retry_local(TODAY);
        assert_eq!(ledger.today(TODAY).unwrap(), (10, false));
        assert!(node.report_with(generation, &fake).advert.ready);
        assert!(node.prepare_probe(Instant::now(), &fake).is_some());
        node.update(config(Some(10)));
        assert!(node.report_with(generation, &fake).advert.limited);
    }
}

#[test]
fn cs17_only_outstanding_failed_writes_pause_quota_admission() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let config = config(Some(100));
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::clone(&ledger),
        config.clone(),
        Intake::default(),
    ));
    let fake = Fake::new();
    verify(&node, &config, &fake);
    let generation = Uuid::new_v4();
    let ready = || node.report_with(generation, &fake).advert.ready;
    node.settle(Uuid::new_v4(), TODAY, None);
    assert!(ready());
    let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_pending BEFORE INSERT ON local_attempts WHEN NEW.total IS NULL
         BEGIN SELECT RAISE(FAIL, '拒绝登记'); END;",
    )
    .unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    node.settle(first, TODAY, None);
    node.settle(second, TODAY, None);
    assert!(!ready());
    let usage = Some(Totals {
        input: 1,
        output: 2,
        total: 3,
    });
    node.settle(first, TODAY, usage);
    assert!(!ready());
    node.settle(second, TODAY, usage);
    assert_eq!(ledger.today(TODAY).unwrap(), (6, true));
    assert!(ready());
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
    assert!(ready());
    assert_eq!(ledger.today(TODAY).unwrap(), (16, true));
}

#[test]
fn cs17_local_ledger_failure_during_ack_explicitly_withdraws_before_post() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let config = config(Some(100));
    let node = Arc::new(Node::new(
        Uuid::new_v4(), Arc::clone(&ledger), config.clone(), Intake::default(),
    ));
    let mut fake = Fake::new();
    verify(&node, &config, &fake);
    let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_local BEFORE INSERT ON local_attempts
         BEGIN SELECT RAISE(FAIL, '拒绝写入'); END;",
    ).unwrap();
    fake.call = Arc::new(|_, emit, _| {
        assert!(!emit(Event::Started), "本机账务已不可用，不得发出 POST");
        (Sample::default(), Some(Fault::Cancelled))
    });
    let generation = Uuid::new_v4();
    let mut request = job(&config, TODAY, false);
    request.proof = node.report_with(generation, &fake).proofs[&config.model];
    let mut withdrawn = false;
    let result = node.execute(generation, &request, &mut |event| {
        match event {
            Event::StartedOn(_) => node.settle(Uuid::new_v4(), TODAY, None),
            Event::Finished(sample, Some(Fault::Offline)) => {
                withdrawn = serde_json::to_value(sample).unwrap()["not_sent"] == true;
            }
            _ => panic!("拒发只应回报发送前离线"),
        }
        true
    }, &|| false, &fake);
    assert!(withdrawn, "应明确通知中心撤销登记");
    assert_eq!(result, Ok(()));
}

#[test]
fn ledger_write_failure_blocks_quota_limited_node_until_next_day() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Ledger::open(root.path()).unwrap());
    let config = config(Some(100));
    let node = Arc::new(Node::new(
        Uuid::new_v4(),
        Arc::clone(&ledger),
        config.clone(),
        Intake::default(),
    ));
    let generation = Uuid::new_v4();
    let fake = Fake::new();
    verify(&node, &config, &fake);
    let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_local BEFORE INSERT ON local_attempts
         BEGIN SELECT RAISE(FAIL, 'fixture write failure'); END;",
    )
    .unwrap();
    assert_eq!(
        run(&node, generation, &job(&config, TODAY, false), &fake, &|| false),
        Ok(None)
    );
    db.execute_batch("DROP TRIGGER reject_local").unwrap();
    assert!(!node.report_with(generation, &fake).advert.ready);
    assert_eq!(
        run(&node, generation, &job(&config, TODAY, false), &fake, &|| false),
        Err(Fault::Offline)
    );

    let tomorrow = Fake {
        now: fake.now + TimeDelta::days(1),
        ..fake
    };
    assert!(node.report_with(generation, &tomorrow).advert.ready);
    assert_eq!(
        run(&node, generation, &job(&config, TOMORROW, false), &tomorrow, &|| false),
        Ok(None)
    );
    assert_eq!(ledger.today(TOMORROW).unwrap().0, 10);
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
        Intake::default(),
    ));
    let generation = Uuid::new_v4();
    let mut fake = Fake::new();
    fake.now += TimeDelta::hours(12) + TimeDelta::seconds(1);
    verify(&node, &config, &fake);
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
    // 昨天分发、今天开始：设置限额时已在途的调用仍完整计入实际开始日。
    assert_eq!(ledger.today(TODAY).unwrap(), (0, false));
    assert_eq!(ledger.today(TOMORROW).unwrap(), (10, false));
    assert_eq!(
        run(
            &node,
            generation,
            &job(&config, TOMORROW, false),
            &fake,
            &|| false
        ),
        Err(Fault::Limited)
    );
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
