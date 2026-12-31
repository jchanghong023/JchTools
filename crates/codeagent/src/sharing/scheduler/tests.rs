#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicI32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver};
use std::thread;

use serde_json::json;

use super::*;
use crate::sharing::Totals;

mod recovery;

const EMPLOYEE: &str = "00000001";
const MODEL: &str = "test-model";
const DAY: i32 = 20_261_231;
const A: Uuid = Uuid::from_u128(1);
const B: Uuid = Uuid::from_u128(2);
const C: Uuid = Uuid::from_u128(3);
const MODEL_VERSION: Uuid = Uuid::from_u128(101);
const OTHER: &str = "other";
const OTHER_VERSION: Uuid = Uuid::from_u128(102);

struct TestClock {
    start: Instant,
    seconds: AtomicU64,
    day: AtomicI32,
}

impl Clock for TestClock {
    fn now(&self) -> Instant {
        self.start + Duration::from_secs(self.seconds.load(Relaxed))
    }

    fn day(&self) -> i32 {
        self.day.load(Relaxed)
    }
}

struct Fixture {
    pool: Arc<Pool>,
    clock: Arc<TestClock>,
    _root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Ledger::open(root.path()).unwrap());
        let clock = Arc::new(TestClock {
            start: Instant::now(),
            seconds: AtomicU64::new(0),
            day: AtomicI32::new(DAY),
        });
        let pool = Arc::new(Pool::with_clock(
            ledger,
            Arc::clone(&clock) as Arc<dyn Clock>,
        ));
        pool.set_catalog(&catalog(&[(MODEL, MODEL_VERSION), (OTHER, OTHER_VERSION)]));
        Self {
            pool,
            clock,
            _root: root,
        }
    }

    fn register(&self, advert: Advert, action: impl Run + 'static) -> Uuid {
        let generation = Uuid::new_v4();
        let ip = format!("192.0.2.{}", advert.id.as_u128());
        register_verified(&self.pool, generation, advert, &ip, "", action);
        generation
    }

    fn dispatch(
        &self,
        stream: bool,
        seconds: u64,
        emit: &mut dyn FnMut(Value) -> bool,
    ) -> Result<(), Fault> {
        dispatch(&self.pool, stream, seconds, emit)
    }
}

fn dispatch(
    pool: &Pool,
    stream: bool,
    seconds: u64,
    emit: &mut dyn FnMut(Value) -> bool,
) -> Result<(), Fault> {
    request_model(pool, MODEL, stream, seconds, emit)
}

fn request_model(
    pool: &Pool,
    model: &str,
    stream: bool,
    seconds: u64,
    emit: &mut dyn FnMut(Value) -> bool,
) -> Result<(), Fault> {
    pool.dispatch(
        EMPLOYEE,
        Uuid::new_v4(),
        ClientResponse::new(&json!({"model":model,"stream":stream})),
        pool.clock.now() + Duration::from_secs(seconds),
        emit,
        &|| false,
    )
}

// CS-14：同一模型声明不足以接单。探测的失败不能变成客户端的失败。
#[test]
fn unverified_declaration_never_receives_business_request() {
    let f = Fixture::new();
    let probes = AtomicU64::new(0);
    let denied_calls = Arc::new(AtomicU64::new(0));
    let denied = Arc::clone(&denied_calls);
    for (id, probe) in [(A, Ok(())), (B, Err(Fault::Forbidden))] {
        probes.fetch_add(1, Relaxed);
        let denied = Arc::clone(&denied);
        let action = move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            assert_eq!(job.body["model"], MODEL);
            assert!(!job.retry);
            start(emit);
            if id == B {
                denied.fetch_add(1, Relaxed);
            }
            finish(emit, probe.err());
            Ok(())
        };
        if probe.is_ok() {
            f.register(advert(id, 1), action);
        } else {
            let generation = Uuid::new_v4();
            assert!(f.pool.register(
                generation,
                advert(id, 1),
                "192.0.2.2",
                "",
                Arc::new(Script(action)),
            ));
            assert!(f.pool.legacy(generation, id));
            assert!(f.pool.heartbeat(generation, advert(id, 1)));
        }
    }
    assert_eq!(probes.load(Relaxed), 2);
    let outcomes = [false, false].map(|stream| f.dispatch(stream, 300, &mut |_| true));
    assert_eq!(denied_calls.load(Relaxed), 0);
    assert_eq!(outcomes, [Ok(()), Ok(())]);
    let (summary, rows) = f.pool.rows();
    assert!(summary.starts_with("在线 2｜可用 1"));
    assert_eq!(rows[1].state, "待升级");
    assert!(!rows[1].ready);
}

// CS-05/CS-14：三台机器的两个模型独立均衡，业务拒绝只移除相关资格。
#[test]
fn three_nodes_balance_only_verified_models_and_restore_after_revalidation() {
    let f = Fixture::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let reject = Arc::new(AtomicI32::new(0));
    let mut c = Uuid::nil();
    for id in [A, B, C] {
        let calls = Arc::clone(&calls);
        let reject = Arc::clone(&reject);
        let mut node = advert(id, 2);
        match id {
            B => node.models = vec![OTHER.into()],
            C => node.models.push(OTHER.into()),
            _ => (),
        }
        let generation = f.register(
            node,
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                assert!(!job.retry);
                let model = job.body["model"].as_str().unwrap();
                calls.lock().unwrap().push((id, model.to_owned()));
                start(emit);
                let denied = id == C && model == MODEL && reject.load(Relaxed) != 0;
                finish(emit, denied.then_some(Fault::Forbidden));
                Ok(())
            },
        );
        if id == C {
            c = generation;
        }
    }
    let request = |model| request_model(&f.pool, model, false, 300, &mut |_| true);
    let observed = || std::mem::take(&mut *calls.lock().unwrap());
    for model in [MODEL, OTHER] {
        assert_eq!(request(model), Ok(()));
        assert_eq!(request(model), Ok(()));
    }
    assert_eq!(
        observed(),
        [
            (A, MODEL.to_owned()),
            (C, MODEL.to_owned()),
            (B, OTHER.to_owned()),
            (C, OTHER.to_owned()),
        ]
    );

    reject.store(1, Relaxed);
    assert_eq!(request(MODEL), Ok(()));
    assert_eq!(request(MODEL), Err(Fault::Forbidden));
    assert_eq!(observed(), [(A, MODEL.to_owned()), (C, MODEL.to_owned())]);
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.available(OTHER), 2);

    // 普通心跳和因另一个模型变化而提高版本的旧 A 凭证均不能恢复 A。
    assert!(f.pool.heartbeat(c, advert(C, 2)));
    assert!(f.pool.report(
        c,
        qualified(
            advert(C, 2),
            3,
            &[(MODEL, MODEL_VERSION, 1), (OTHER, OTHER_VERSION, 3),]
        )
    ));
    assert_eq!(request(MODEL), Ok(()));
    assert_eq!(request(MODEL), Ok(()));
    assert_eq!(request(OTHER), Ok(()));
    assert_eq!(request(OTHER), Ok(()));
    assert_eq!(
        observed(),
        [
            (A, MODEL.to_owned()),
            (A, MODEL.to_owned()),
            (B, OTHER.to_owned()),
            (C, OTHER.to_owned()),
        ]
    );

    reject.store(0, Relaxed);
    assert!(f.pool.report(
        c,
        qualified(
            advert(C, 2),
            4,
            &[(MODEL, MODEL_VERSION, 4), (OTHER, OTHER_VERSION, 3),]
        )
    ));
    assert_eq!(request(MODEL), Ok(()));
    assert_eq!(observed(), [(C, MODEL.to_owned())]);
}

#[test]
fn catalog_generation_and_current_connection_gate_reports() {
    let f = Fixture::new();
    let generation = f.register(
        advert(A, 2),
        |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            finish(emit, None);
            Ok(())
        },
    );
    let replacement = Uuid::from_u128(103);
    f.pool.set_catalog(&catalog(&[(OTHER, OTHER_VERSION)]));
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::UnknownModel)
    );
    let stale = qualified(advert(A, 2), 2, &[(MODEL, MODEL_VERSION, 1)]);
    assert!(f.pool.report(generation, stale.clone()));
    f.pool
        .set_catalog(&catalog(&[(MODEL, replacement), (OTHER, OTHER_VERSION)]));
    assert!(f.pool.report(
        generation,
        qualified(
            advert(A, 2),
            3,
            &[(MODEL, MODEL_VERSION, 3), ("foreign", replacement, 3),]
        )
    ));
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    assert_eq!(
        request_model(&f.pool, "foreign", false, 300, &mut |_| true),
        Err(Fault::UnknownModel)
    );

    assert!(f.pool.report(
        generation,
        qualified(advert(A, 2), 4, &[(MODEL, replacement, 4)])
    ));
    assert!(f.pool.report(generation, stale));
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    f.pool.disconnect(A, generation);
    let next = Uuid::new_v4();
    assert!(f.pool.register(
        next,
        advert(A, 2),
        "192.0.2.1",
        "",
        Arc::new(Script(|_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| panic!(
            "新连接尚未上报资格"
        ),))
    ));
    assert!(!f.pool.report(
        generation,
        qualified(advert(A, 2), 5, &[(MODEL, replacement, 5)])
    ));
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
}

#[test]
fn late_business_denial_cannot_revoke_newer_model_proof() {
    let f = Fixture::new();
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Mutex::new(release_rx);
    let calls = AtomicI32::new(0);
    let generation = f.register(
        advert(A, 2),
        move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            let denied = calls.fetch_add(1, Relaxed) == 0;
            if denied {
                entered_tx.send(()).unwrap();
                recv(&release_rx.lock().unwrap());
            }
            finish(emit, denied.then_some(Fault::UnknownModel));
            Ok(())
        },
    );
    let pool = Arc::clone(&f.pool);
    let worker = thread::spawn(move || dispatch(&pool, false, 300, &mut |_| true));
    recv(&entered_rx);
    assert!(f.pool.report(generation, qualified(advert(A, 2), 2, &[])));
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    assert!(f.pool.report(
        generation,
        qualified(advert(A, 2), 3, &[(MODEL, MODEL_VERSION, 3)])
    ));
    release_tx.send(()).unwrap();
    assert_eq!(worker.join().unwrap(), Err(Fault::UnknownModel));
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
}

type Emit<'a> = dyn FnMut(Event) -> bool + 'a;
type Cancel<'a> = dyn Fn() -> bool + 'a;

trait Run: Fn(Job, &mut Emit<'_>, &Cancel<'_>) -> Result<(), Fault> + Send + Sync {}
impl<F> Run for F where F: Fn(Job, &mut Emit<'_>, &Cancel<'_>) -> Result<(), Fault> + Send + Sync {}

struct Script<F>(F);
impl<F: Run> Endpoint for Script<F> {
    fn execute(&self, job: Job, emit: &mut Emit<'_>, cancel: &Cancel<'_>) -> Result<(), Fault> {
        (self.0)(job, emit, cancel)
    }
}

fn advert(id: Uuid, capacity: u32) -> Advert {
    Advert {
        id,
        capacity,
        models: vec![MODEL.to_owned()],
        old_load: 0,
        ready: true,
        limited: false,
        refreshing: false,
    }
}

fn catalog(models: &[(&str, Uuid)]) -> Catalog {
    Catalog {
        serial: 1,
        models: models
            .iter()
            .map(|(model, _)| (*model).to_owned())
            .collect(),
        model: models
            .first()
            .map_or_else(String::new, |(model, _)| (*model).to_owned()),
        versions: models
            .iter()
            .map(|(model, version)| ((*model).to_owned(), *version))
            .collect(),
    }
}

fn qualified(mut advert: Advert, revision: u64, grants: &[(&str, Uuid, u64)]) -> Report {
    advert.models = grants
        .iter()
        .map(|(model, _, _)| (*model).to_owned())
        .collect();
    Report {
        advert,
        versions: grants
            .iter()
            .map(|(model, version, _)| ((*model).to_owned(), *version))
            .collect(),
        proofs: grants
            .iter()
            .map(|(model, _, proof)| ((*model).to_owned(), *proof))
            .collect(),
        revision,
    }
}

fn register_verified(
    pool: &Pool,
    generation: Uuid,
    advert: Advert,
    ip: &str,
    login: &str,
    action: impl Run + 'static,
) {
    if pool.register(
        generation,
        advert.clone(),
        ip,
        login,
        Arc::new(Script(action)),
    ) {
        let grants = advert
            .models
            .iter()
            .map(|model| {
                let version = match model.as_str() {
                    MODEL => MODEL_VERSION,
                    OTHER => OTHER_VERSION,
                    _ => panic!("未知测试模型"),
                };
                (model.as_str(), version, 1)
            })
            .collect::<Vec<_>>();
        assert!(pool.report(generation, qualified(advert.clone(), 1, &grants)));
    }
}

fn start(emit: &mut Emit<'_>) {
    assert!(emit(Event::Started));
}

fn finish(emit: &mut Emit<'_>, fault: Option<Fault>) {
    assert!(emit(Event::Finished(
        Sample {
            success: fault.is_none(),
            ..Sample::default()
        },
        fault
    )));
}

fn chunk(label: &str) -> Event {
    Event::Chunk(json!({"choices":[{"index":0,"delta":{"content":label}}]}))
}

fn tokens(total: u64) -> Totals {
    Totals {
        input: total / 2,
        output: total - total / 2,
        total,
    }
}

fn recv<T>(rx: &Receiver<T>) -> T {
    rx.recv_timeout(Duration::from_secs(3)).unwrap()
}

fn register_at(pool: &Pool, id: Uuid, ip: &str, login: &str) -> Uuid {
    let generation = Uuid::new_v4();
    register_verified(
        pool,
        generation,
        advert(id, 1),
        ip,
        login,
        |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            finish(emit, None);
            Ok(())
        },
    );
    generation
}

// CS-02：同一 IP 只有断开或过期后才允许接管。
#[test]
fn same_ip_replaces_previous_registration() {
    for disconnected in [false, true] {
        let f = Fixture::new();
        let register = |id, ip: &str, login: &str| register_at(&f.pool, id, ip, login);
        let ip = "192.0.2.1";
        let old = register(A, ip, "old");
        f.clock.seconds.store(RENT.as_secs() - 1, Relaxed);
        for id in [A, B] {
            let denied = register(id, ip, "denied");
            assert!(!f.pool.current(id, denied));
            assert!(f.pool.current(A, old));
        }
        assert_eq!(f.pool.rows().1[0].login, "old");
        if disconnected {
            f.pool.disconnect(A, old);
        } else {
            f.clock.seconds.fetch_add(1, Relaxed);
        }
        let new = register(B, ip, "new");
        register(A, ip, "old");
        let (_, rows) = f.pool.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, B.to_string());
        assert_eq!(rows[0].login, "new");
        assert_eq!(f.pool.available(MODEL), 1);
        assert!(!f.pool.current(A, old));
        assert!(!f.pool.heartbeat(old, advert(A, 1)));
        f.pool.disconnect(A, old);
        assert!(f.pool.current(B, new));
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));

        let moved = register(B, "192.0.2.2", "new");
        let other = register(C, ip, "other");
        register(B, ip, "conflict");
        assert!(f.pool.current(B, moved));
        assert!(f.pool.current(C, other));
        assert_eq!(f.pool.rows().1.len(), 2);
        assert_eq!(f.pool.available(MODEL), 2);
    }
}

// CS-02：同 IP 并发注册只允许一个成功，繁忙不能被视为离线。
#[test]
fn concurrent_registration_keeps_busy_owner() {
    let f = Fixture::new();
    let ip = "192.0.2.1";
    let barrier = std::sync::Barrier::new(2);
    let results = thread::scope(|scope| {
        [A, B]
            .map(|id| {
                let (barrier, pool) = (&barrier, &f.pool);
                scope.spawn(move || {
                    barrier.wait();
                    (id, register_at(pool, id, ip, "first"))
                })
            })
            .map(|worker| worker.join().unwrap())
    });
    let mut owners = results
        .into_iter()
        .filter(|&(id, generation)| f.pool.current(id, generation));
    let (id, generation) = owners.next().unwrap();
    assert!(owners.next().is_none());
    let _slot = f
        .pool
        .reserve(&BTreeSet::from([id]), MODEL, MODEL_VERSION, false)
        .unwrap();
    register_at(&f.pool, C, ip, "late");
    assert!(f.pool.current(id, generation));
    assert_eq!(f.pool.available(MODEL), 0);
}

// CS-05：100 次真实分发且重注册不增加机器权重。
#[test]
fn serial_rotation_shares_requests_equally() {
    let f = Fixture::new();
    let counts = Arc::new([const { AtomicU64::new(0) }; 3]);
    for (i, id) in [A, B, C, A].into_iter().enumerate() {
        let counts = Arc::clone(&counts);
        f.register(
            advert(id, 2),
            move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                counts[i % 3].fetch_add(1, Relaxed);
                start(emit);
                finish(emit, None);
                Ok(())
            },
        );
    }
    for _ in 0..100 {
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    }
    assert_eq!(
        counts.each_ref().map(|count| count.load(Relaxed)),
        [34, 33, 33]
    );
}

// CS-05：按窗口内分配次数衡量负载，同次数轮转时允许选择仍有请求在途的节点。
#[test]
fn least_loaded_node_wins_before_rotation() {
    let f = Fixture::new();
    let (entered_tx, entered_rx) = channel();
    let (exit_tx, exit_rx) = channel();
    let exit_rx = Mutex::new(exit_rx);
    f.register(
        advert(A, 3),
        move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            entered_tx.send(()).unwrap();
            recv(&exit_rx.lock().unwrap());
            finish(emit, None);
            Ok(())
        },
    );
    drop(
        f.pool
            .reserve(&BTreeSet::from([A]), MODEL, MODEL_VERSION, false)
            .unwrap(),
    );
    let busy = Arc::clone(&f.pool);
    let worker = thread::spawn(move || dispatch(&busy, false, 300, &mut |_| true));
    recv(&entered_rx);
    f.register(
        advert(B, 3),
        |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            assert!(emit(chunk("less loaded")));
            finish(emit, None);
            Ok(())
        },
    );
    // A 已获分配两次，B 连续接两次后次数相同，下一次应轮到 A。
    for _ in 0..2 {
        let mut selected = None;
        assert_eq!(
            f.dispatch(false, 300, &mut |chunk| {
                selected = Some(chunk);
                true
            }),
            Ok(())
        );
        assert_eq!(
            selected.unwrap()["choices"][0]["delta"]["content"],
            "less loaded"
        );
    }
    let both = BTreeSet::from([A, B]);
    assert_eq!(
        f.pool
            .reserve(&both, MODEL, MODEL_VERSION, false)
            .unwrap()
            .id,
        A
    );
    exit_tx.send(()).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(()));
}

// CS-02/CS-05：同址重连和在线换址都保留窗口，满 60 秒才淘汰到期记录。
#[test]
fn routing_window_expires_each_assignment_after_sixty_seconds() {
    for reconnect in [true, false] {
        let f = Fixture::new();
        let register = |id, ip| {
            let mut node = advert(id, 2);
            node.models.push(OTHER.into());
            let generation = Uuid::new_v4();
            register_verified(
                &f.pool,
                generation,
                node,
                ip,
                "",
                |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| unreachable!(),
            );
            assert!(f.pool.current(id, generation));
            generation
        };
        let old = register(A, "192.0.2.1");
        let b = register(B, "192.0.2.2");
        let pick = |ids, model: &str| {
            let version = if model == MODEL {
                MODEL_VERSION
            } else {
                OTHER_VERSION
            };
            f.pool.reserve(&ids, model, version, false).unwrap().id
        };
        let both = || BTreeSet::from([A, B]);
        assert_eq!(pick(both(), MODEL), A);
        assert_eq!(pick(both(), OTHER), A);
        assert_eq!(pick(BTreeSet::from([A]), MODEL), A);
        advance(&f.clock, &f.pool, old, b, 1);
        assert_eq!(pick(both(), MODEL), B);
        advance(&f.clock, &f.pool, old, b, 58);
        let ip = if reconnect {
            f.pool.disconnect(A, old);
            "192.0.2.1"
        } else {
            "192.0.2.3"
        };
        let a = register(A, ip);
        assert!(!f.pool.current(A, old));
        // 若 A 的历史被清空，它会凭零次分配抢在已有一次的 B 前面。
        assert_eq!(pick(both(), MODEL), B);
        assert_eq!(pick(both(), MODEL), A);
        advance(&f.clock, &f.pool, a, b, 1);
        // A 在第 0 秒的两次分配已过期，剩 A 一次、B 两次，优先 A。
        assert_eq!(pick(both(), MODEL), A);
    }
}

// CS-05：单节点配置三路时，第四路不能进入上游；这不包含绕过中心的直连。
#[test]
fn three_shared_slots_reject_a_fourth_until_completion() {
    let f = Fixture::new();
    let (entered_tx, entered_rx) = channel();
    let (exit_tx, exit_rx) = channel();
    let exit_rx = Mutex::new(exit_rx);
    f.register(
        advert(A, 3),
        move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            entered_tx.send(()).unwrap();
            recv(&exit_rx.lock().unwrap());
            finish(emit, None);
            Ok(())
        },
    );
    thread::scope(|scope| {
        let pool = &f.pool;
        for _ in 0..3 {
            scope.spawn(|| assert_eq!(dispatch(pool, true, 300, &mut |_| true), Ok(())));
            recv(&entered_rx);
        }
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
        for _ in 0..3 {
            exit_tx.send(()).unwrap();
        }
    });
    exit_tx.send(()).unwrap();
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
}

// CS-02/CS-05：原子占位、忙时拒绝、换代只扣未退出旧调用且旧结束不能归还新名额。
#[test]
fn atomic_slots_survive_generation_replacement() {
    let f = Fixture::new();
    let (entered_tx, entered_rx) = channel();
    let (exit_tx, exit_rx) = channel();
    let exit_rx = Arc::new(Mutex::new(exit_rx));
    let old = f.register(
        advert(A, 2),
        move |_: Job, emit: &mut Emit<'_>, cancel: &Cancel<'_>| {
            start(emit);
            entered_tx.send(()).unwrap();
            recv(&exit_rx.lock().unwrap());
            assert!(cancel());
            Err(Fault::Offline)
        },
    );
    let first_pool = Arc::clone(&f.pool);
    let first = thread::spawn(move || dispatch(&first_pool, true, 300, &mut |_| true));
    let second_pool = Arc::clone(&f.pool);
    let second = thread::spawn(move || dispatch(&second_pool, true, 300, &mut |_| true));
    recv(&entered_rx);
    recv(&entered_rx);
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    let (new_tx, new_rx) = channel();
    let (done_tx, done_rx) = channel();
    let done_rx = Mutex::new(done_rx);
    let mut next = advert(A, 2);
    next.old_load = 2;
    f.pool.disconnect(A, old);
    let current = f.register(
        next.clone(),
        move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            new_tx.send(()).unwrap();
            recv(&done_rx.lock().unwrap());
            finish(emit, None);
            Ok(())
        },
    );
    f.pool.disconnect(A, old);
    assert!(!f.pool.heartbeat(old, advert(A, 2)));
    assert_eq!(f.pool.available(MODEL), 0);
    exit_tx.send(()).unwrap();
    next.old_load = 1;
    assert!(f
        .pool
        .report(current, qualified(next, 1, &[(MODEL, MODEL_VERSION, 1)])));
    assert_eq!(f.pool.available(MODEL), 1);
    let active_pool = Arc::clone(&f.pool);
    let active = thread::spawn(move || dispatch(&active_pool, true, 300, &mut |_| true));
    recv(&new_rx);
    assert_eq!(f.pool.available(MODEL), 0);
    exit_tx.send(()).unwrap();
    assert_eq!(first.join().unwrap(), Err(Fault::Busy));
    assert_eq!(second.join().unwrap(), Err(Fault::Busy));
    assert_eq!(f.pool.available(MODEL), 0);
    assert!(f.pool.report(
        current,
        qualified(advert(A, 2), 1, &[(MODEL, MODEL_VERSION, 1)])
    ));
    assert_eq!(f.pool.rows().1[0].load, "1/2");
    done_tx.send(()).unwrap();
    assert_eq!(active.join().unwrap(), Ok(()));
    assert_eq!(f.pool.rows().1[0].load, "0/2");
}

fn advance(clock: &TestClock, pool: &Pool, generation: Uuid, standby: Uuid, mut seconds: u64) {
    while seconds != 0 {
        let step = seconds.min(10);
        clock.seconds.fetch_add(step, Relaxed);
        assert!(pool.heartbeat(generation, advert(A, 2)));
        assert!(pool.heartbeat(standby, advert(B, 2)));
        seconds -= step;
    }
}

fn auth_clock_case(deadline: u64) -> (Result<(), Fault>, usize, Vec<Value>) {
    let f = Fixture::new();
    let standby = f.register(advert(B, 2), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
        panic!("不应换机")
    });
    let generation = Uuid::new_v4();
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let pool = Arc::downgrade(&f.pool);
    let clock = Arc::clone(&f.clock);
    let observed = Arc::clone(&attempts);
    register_verified(
        &f.pool,
        generation,
        advert(A, 2),
        "192.0.2.1",
        "",
        move |job: Job, emit: &mut Emit<'_>, cancel: &Cancel<'_>| {
            let pool = pool.upgrade().unwrap();
            observed.lock().unwrap().push((job.retry, job.remaining_ms));
            start(emit);
            if job.retry {
                advance(&clock, &pool, generation, standby, 20);
                assert!(!cancel());
                assert!(emit(chunk("retry")));
                finish(emit, None);
            } else {
                advance(&clock, &pool, generation, standby, 55);
                assert!(emit(Event::Refreshing));
                assert_eq!(pool.available(MODEL), 1);
                assert_eq!(pool.rows().1[0].state, "刷新中");
                advance(&clock, &pool, generation, standby, 45);
                if cancel() {
                    return Err(Fault::Cancelled);
                }
                assert!(pool.report(generation, qualified(advert(A, 2), 2, &[])));
                finish(emit, Some(Fault::Auth));
            }
            Ok(())
        },
    );
    let mut chunks = Vec::new();
    let result = f.dispatch(false, deadline, &mut |value| {
        chunks.push(value);
        true
    });
    let attempts = attempts.lock().unwrap();
    if deadline > 120 {
        assert_eq!(
            *attempts,
            vec![(false, deadline * 1000), (true, (deadline - 100) * 1000)]
        );
    }
    (result, attempts.len(), chunks)
}

// CS-06/CS-07：首事件、刷新、原机重试独立计时，总时限优先。
#[test]
fn recovery_uses_independent_phase_limits_but_shared_deadline() {
    let (result, attempts, chunks) = auth_clock_case(300);
    assert_eq!(result, Ok(()));
    assert_eq!(attempts, 2);
    assert_eq!(chunks[0]["choices"][0]["delta"]["content"], "retry");
    let (result, attempts, chunks) = auth_clock_case(90);
    assert_eq!(result, Err(Fault::Deadline));
    assert_eq!(attempts, 1);
    assert_eq!(chunks, Vec::<Value>::new());
}

// CS-06/CS-07：刷新失败直接换机；成功刷新的原机再次拒绝也只允许重试一次。
#[test]
fn recovery_failure_and_second_auth_fall_back() {
    for refresh_succeeds in [false, true] {
        let f = Fixture::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let a = Arc::clone(&calls);
        let b = Arc::clone(&calls);
        f.register(
            advert(A, 2),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                a.lock().unwrap().push((A, job.retry));
                start(emit);
                if !job.retry {
                    assert!(emit(Event::Refreshing));
                }
                finish(
                    emit,
                    Some(if refresh_succeeds {
                        Fault::Auth
                    } else {
                        Fault::RefreshFailed
                    }),
                );
                Ok(())
            },
        );
        f.register(
            advert(B, 2),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                b.lock().unwrap().push((B, job.retry));
                start(emit);
                finish(emit, None);
                Ok(())
            },
        );
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
        let expected = if refresh_succeeds {
            vec![(A, false), (A, true), (B, false)]
        } else {
            vec![(A, false), (B, false)]
        };
        assert_eq!(*calls.lock().unwrap(), expected);
        let (summary, rows) = f.pool.rows();
        assert!(summary.ends_with("换机 1｜成功 1"));
        assert_eq!(rows[0].state, "冷却中");
        assert_eq!(rows[0].metrics[0].success, "0.0%");
        assert_eq!(rows[1].metrics[0].success, "100.0%");
    }
}

// CS-07：429 保留范围；只对全部明确达限返回额度错误。
#[test]
fn quota_cooling_and_request_faults_have_distinct_scope() {
    let f = Fixture::new();
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    let a = f.register(
        advert(A, 2),
        |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            assert!(!job.retry);
            start(emit);
            finish(emit, Some(Fault::Quota(Some(20))));
            Ok(())
        },
    );
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(20)))
    );
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(20)))
    );
    register_at(&f.pool, C, "192.0.2.1", "late");
    assert!(f.pool.current(A, a));
    assert_eq!(f.pool.cooldown(A), 20);
    let mut limited = advert(B, 2);
    limited.limited = true;
    let b = f.register(limited, |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
        panic!("达限不分发")
    });
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(20)))
    );
    let mut busy = advert(B, 2);
    busy.old_load = 2;
    assert!(f.pool.heartbeat(b, busy));
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    assert!(f.pool.heartbeat(a, advert(A, 2)));
    assert_eq!(f.pool.rows().1[0].cooldown, 20);
    f.pool.disconnect(B, b);
    // 仍在注册表里的离线节点与额度冷却并存，不是“所有节点都耗尽额度”。
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    for fault in [
        Fault::Rate(Some(9)),
        Fault::Rate(None),
        Fault::Forbidden,
        Fault::Invalid,
        Fault::UnknownModel,
    ] {
        let f = Fixture::new();
        f.register(
            advert(A, 2),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                assert!(!job.retry);
                start(emit);
                finish(emit, Some(fault));
                Ok(())
            },
        );
        f.register(advert(B, 2), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
            panic!("请求或全局错误不得换机")
        });
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(fault));
    }
}

// CS-02：同一 UUID 在线换址不清除或重置已生效的冷却。
#[test]
fn moving_to_a_new_ip_preserves_the_original_cooldown_deadline() {
    let f = Fixture::new();
    let old = f.register(
        advert(A, 1),
        |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            finish(emit, Some(Fault::Quota(Some(20))));
            Ok(())
        },
    );
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(20)))
    );
    f.clock.seconds.store(7, Relaxed);
    let new = register_at(&f.pool, A, "192.0.2.3", "moved");
    assert!(f.pool.current(A, new));
    assert!(!f.pool.current(A, old));
    let (_, rows) = f.pool.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ip, "192.0.2.3");
    assert_eq!(rows[0].cooldown, 13);
    f.clock.seconds.store(19, Relaxed);
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(1)))
    );
    f.clock.seconds.store(20, Relaxed);
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
}

#[test]
fn quota_survives_old_address_takeover_and_uuid_reconnect() {
    let f = Fixture::new();
    let old = f.register(
        advert(A, 1),
        |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            finish(emit, Some(Fault::Quota(Some(20))));
            Ok(())
        },
    );
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(20)))
    );
    f.pool.disconnect(A, old);
    let replacement = register_at(&f.pool, B, "192.0.2.1", "new");
    f.clock.seconds.store(7, Relaxed);
    register_at(&f.pool, A, "192.0.2.3", "moved");
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.cooldown(A), 13);
    assert_eq!(f.pool.cooldown(B), 0);
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    assert!(f.pool.current(B, replacement));
    f.clock.seconds.store(20, Relaxed);
    assert_eq!(f.pool.available(MODEL), 2);
}

#[test]
fn concurrent_quota_replies_keep_the_longest_unexpired_wait() {
    let f = Fixture::new();
    let (started_tx, started_rx) = channel();
    let (finish_tx, finish_rx) = channel();
    let finish_rx = Mutex::new(finish_rx);
    let count = AtomicU64::new(0);
    let generation = f.register(
        advert(A, 2),
        move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            if count.fetch_add(1, Relaxed) == 0 {
                started_tx.send(()).unwrap();
                recv(&finish_rx.lock().unwrap());
                finish(emit, Some(Fault::Quota(Some(5))));
            } else {
                finish(emit, Some(Fault::Quota(Some(120))));
            }
            Ok(())
        },
    );
    thread::scope(|scope| {
        let shorter = scope.spawn(|| f.dispatch(false, 300, &mut |_| true));
        recv(&started_rx);
        assert_eq!(
            f.dispatch(false, 300, &mut |_| true),
            Err(Fault::Quota(Some(120)))
        );
        f.clock.seconds.store(2, Relaxed);
        finish_tx.send(()).unwrap();
        assert_eq!(shorter.join().unwrap(), Err(Fault::Quota(Some(118))));
    });
    for second in [29, 58, 87, 116, 119] {
        f.clock.seconds.store(second, Relaxed);
        assert!(f.pool.heartbeat(generation, advert(A, 2)));
    }
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(1)))
    );
    f.clock.seconds.store(120, Relaxed);
    assert_eq!(f.pool.available(MODEL), 1);
}

// CS-07/CS-16：过期冷却仅放一个真实请求；成功后恢复整个容量，30 秒无续约剔除。
#[test]
fn single_probe_and_lease_expiration() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let (probe_tx, probe_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Mutex::new(release_rx);
    let generation = f.register(
        advert(A, 3),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            assert!(!job.retry);
            start(emit);
            if observed.fetch_add(1, Relaxed) == 0 {
                finish(emit, Some(Fault::Quota(Some(4))));
            } else {
                probe_tx.send(()).unwrap();
                recv(&release_rx.lock().unwrap());
                finish(emit, None);
            }
            Ok(())
        },
    );
    assert_eq!(f.pool.rows().1[0].metrics[0].success, "—");
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(4)))
    );
    f.clock.seconds.store(2, Relaxed);
    assert_eq!(f.pool.rows().1[0].cooldown, 2);
    f.clock.seconds.store(4, Relaxed);
    let active = Arc::clone(&f.pool);
    let worker = thread::spawn(move || dispatch(&active, true, 300, &mut |_| true));
    recv(&probe_rx);
    assert_eq!(f.pool.rows().1[0].state, "恢复试探中");
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    release_tx.send(()).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(()));
    assert_eq!(calls.load(Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.rows().1[0].state, "就绪");
    f.clock.seconds.store(30, Relaxed);
    assert_eq!(f.pool.available(MODEL), 0);
    assert!(!f.pool.heartbeat(generation, advert(A, 3)));
    assert_eq!(f.pool.rows().1[0].reason, "心跳已过期");
    assert_eq!(f.pool.rows().1[0].load, "—（过期）");
}

// CS-07/CS-12/CS-13：失败的非流式分片不输出，切换后迟到用量按原尝试去重。
#[test]
fn failed_chunks_are_discarded_but_late_tokens_are_settled() {
    for fault in [Fault::Broken, Fault::Timeout, Fault::Offline] {
        let f = Fixture::new();
        let (attempt_tx, attempt_rx) = channel();
        f.register(
            advert(A, 2),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                assert!(!job.retry);
                start(emit);
                attempt_tx.send(job.attempt).unwrap();
                assert!(emit(chunk("failed")));
                finish(emit, Some(fault));
                Ok(())
            },
        );
        f.register(
            advert(B, 2),
            |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                assert!(!job.retry);
                start(emit);
                assert!(emit(chunk("winner")));
                assert!(emit(Event::Usage(tokens(80))));
                finish(emit, None);
                Ok(())
            },
        );
        let mut chunks = Vec::new();
        assert_eq!(
            f.dispatch(false, 300, &mut |value| {
                chunks.push(value);
                true
            }),
            Ok(())
        );
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0]["choices"][0]["delta"]["content"], "winner");
        let usage = || f.pool.ledger.snapshot(DAY).unwrap().ranges[2].clone();
        assert_eq!(usage().missing, 1);
        assert_eq!(usage().employees[0].tokens, tokens(80));
        let attempt = recv(&attempt_rx);
        assert!(f.pool.ledger.settle(attempt, B, tokens(100)).is_err());
        f.pool.ledger.settle(attempt, A, tokens(20)).unwrap();
        f.pool.ledger.settle(attempt, A, tokens(20)).unwrap();
        assert_eq!(usage().missing, 0);
        assert_eq!(usage().employees[0].tokens, tokens(100));
        assert_eq!(
            usage()
                .nodes
                .iter()
                .map(|node| node.tokens.total)
                .collect::<Vec<_>>(),
            vec![80, 20]
        );
    }
}

#[test]
fn flow_review_fallback_uses_already_registered_node_that_becomes_idle() {
    let f = Fixture::new();
    let mut busy = advert(B, 1);
    busy.old_load = 1;
    let b = f.register(busy, |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
        assert_eq!(job.body["model"], MODEL);
        assert!(!job.retry);
        start(emit);
        assert!(emit(chunk("recovered")));
        finish(emit, None);
        Ok(())
    });
    let pool = Arc::downgrade(&f.pool);
    f.register(
        advert(A, 1),
        move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            assert!(pool.upgrade().unwrap().heartbeat(b, advert(B, 1)));
            finish(emit, Some(Fault::Broken));
            Ok(())
        },
    );
    let mut output = Vec::new();
    assert_eq!(
        f.dispatch(false, 300, &mut |value| {
            output.push(value);
            true
        }),
        Ok(())
    );
    assert_eq!(
        output,
        [json!({"choices":[{"index":0,"delta":{"content":"recovered"}}]})]
    );
}

#[test]
fn flow_review_explicit_limit_wins_even_with_all_slots_busy() {
    let f = Fixture::new();
    let mut full = advert(A, 1);
    full.old_load = 1;
    let a = f.register(full.clone(), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
        panic!("满载或达限时均不可分发")
    });
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    full.limited = true;
    assert!(f.pool.heartbeat(a, full));
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(None))
    );
}

#[test]
fn flow_review_auth_retry_cannot_use_proof_revoked_by_another_request() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let pool = Arc::downgrade(&f.pool);
    f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            if observed.fetch_add(1, Relaxed) == 0 {
                assert_eq!(
                    dispatch(&pool.upgrade().unwrap(), false, 300, &mut |_| true),
                    Err(Fault::Forbidden)
                );
                assert!(emit(Event::Refreshing));
                finish(emit, Some(Fault::Auth));
            } else {
                finish(emit, (!job.retry).then_some(Fault::Forbidden));
            }
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
    assert_eq!(calls.load(Relaxed), 2);
}

#[test]
fn flow_review_deleted_model_only_allows_the_already_bound_recovery() {
    for reintroduced in [false, true] {
        let f = Fixture::new();
        let pool = Arc::downgrade(&f.pool);
        f.register(
            advert(A, 2),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                start(emit);
                if job.retry {
                    assert!(!reintroduced, "同名新代不能继续旧请求");
                    finish(emit, None);
                } else {
                    assert!(emit(Event::Refreshing));
                    let pool = pool.upgrade().unwrap();
                    let removed = catalog(&[(OTHER, OTHER_VERSION)]);
                    pool.set_catalog(&removed);
                    if reintroduced {
                        pool.set_catalog(&catalog(&[
                            (MODEL, Uuid::from_u128(103)),
                            (OTHER, OTHER_VERSION),
                        ]));
                        pool.set_catalog(&removed);
                    }
                    finish(emit, Some(Fault::Auth));
                }
                Ok(())
            },
        );
        assert_eq!(
            f.dispatch(false, 300, &mut |_| true),
            if reintroduced {
                Err(Fault::UnknownModel)
            } else {
                Ok(())
            }
        );
        assert_eq!(
            f.dispatch(false, 300, &mut |_| true),
            Err(Fault::UnknownModel)
        );
    }
}

// CS-07：未转发的用量块不提交响应；失败后不会临时扩大初始候选。
#[test]
fn hidden_usage_does_not_commit_and_late_join_does_not_expand_candidates() {
    let f = Fixture::new();
    let pool = Arc::downgrade(&f.pool);
    f.register(
        advert(A, 1),
        move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            assert!(emit(Event::Chunk(
                json!({"choices":[],"usage":{"total_tokens":20}})
            )));
            register_verified(
                &pool.upgrade().unwrap(),
                Uuid::new_v4(),
                advert(B, 1),
                "192.0.2.2",
                "",
                |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                    start(emit);
                    assert!(emit(chunk("new node")));
                    finish(emit, None);
                    Ok(())
                },
            );
            finish(emit, Some(Fault::Broken));
            Ok(())
        },
    );
    assert_eq!(
        f.dispatch(true, 300, &mut |_| panic!("用量块不应下发")),
        Err(Fault::Busy)
    );
    let mut value = None;
    assert_eq!(
        f.dispatch(true, 300, &mut |chunk| {
            value = Some(chunk);
            true
        }),
        Ok(())
    );
    assert_eq!(value.unwrap()["choices"][0]["delta"]["content"], "new node");
}

// CS-07/CS-16：发送头后的断流或取消均不回放；取消传播但已取得用量不丢。
#[test]
fn committed_stream_never_replays_and_cancellation_excludes_sample() {
    for client_cancelled in [false, true] {
        let f = Fixture::new();
        f.register(
            advert(A, 1),
            move |_: Job, emit: &mut Emit<'_>, cancel: &Cancel<'_>| {
                start(emit);
                assert_eq!(emit(chunk("first")), !client_cancelled);
                assert_eq!(cancel(), client_cancelled);
                assert_eq!(emit(Event::Usage(tokens(20))), !client_cancelled);
                let fault = if client_cancelled {
                    Fault::Cancelled
                } else {
                    Fault::Broken
                };
                assert_eq!(
                    emit(Event::Finished(
                        Sample {
                            first_ms: Some(10),
                            ..Sample::default()
                        },
                        Some(fault)
                    )),
                    !client_cancelled
                );
                Ok(())
            },
        );
        f.register(advert(B, 1), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
            panic!("发送头后不得回放")
        });
        let mut headers = false;
        let result = f.dispatch(true, 300, &mut |_| {
            assert!(!headers);
            headers = true;
            !client_cancelled
        });
        assert!(headers);
        assert_eq!(
            result,
            Err(if client_cancelled {
                Fault::Cancelled
            } else {
                Fault::Broken
            })
        );
        let (summary, rows) = f.pool.rows();
        assert!(summary.ends_with("换机 0｜成功 0"));
        assert_eq!(rows[0].load, "0/1");
        assert_eq!(
            rows[0].metrics[0].success,
            if client_cancelled { "—" } else { "0.0%" }
        );
        assert_eq!(
            f.pool.ledger.snapshot(DAY).unwrap().ranges[0].employees[0].tokens,
            tokens(20)
        );
    }
}

// CS-15/CS-16：两个有用样本跨日按样本和时长加权；零时长不污染速度。
#[test]
fn displayed_metrics_use_attempt_day_and_weighted_speed() {
    let f = Fixture::new();
    let next = 20_270_101;
    let count = AtomicU64::new(0);
    f.register(
        advert(A, 1),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            let (first_ms, generation_ms, total, day) = match count.fetch_add(1, Relaxed) {
                0 => (10, 1_000, 20, DAY),
                1 => (70, 3_000, 120, next),
                _ => (40, 0, 1_000, next),
            };
            assert_eq!(job.day, day);
            start(emit);
            assert!(emit(Event::Usage(tokens(total))));
            assert!(emit(Event::Finished(
                Sample {
                    success: true,
                    first_ms: Some(first_ms),
                    generation_ms,
                    ..Sample::default()
                },
                None
            )));
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    f.clock.day.store(next, Relaxed);
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    let (_, rows) = f.pool.rows();
    assert_eq!(rows[0].metrics[0].first, "55 ms");
    assert_eq!(rows[0].metrics[1].speed, "20.0 Token/s");
    assert_eq!(rows[0].metrics[2].first, "40 ms");
    assert_eq!(rows[0].metrics[2].speed, "17.5 Token/s");
}

#[test]
fn offline_after_admission_withdraws_only_with_explicit_pre_send_notice() {
    for not_sent in [false, true] {
        let f = Fixture::new();
        f.register(advert(A, 1), move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            assert!(emit(Event::StartedOn(DAY)));
            let mut payload = serde_json::to_value(Sample::default()).unwrap();
            if not_sent {
                payload["not_sent"] = serde_json::Value::Bool(true);
            }
            let sample = serde_json::from_value(payload).unwrap();
            assert!(emit(Event::Finished(sample, Some(Fault::Offline))));
            Ok(())
        });
        assert!(f.dispatch(false, 300, &mut |_| true).is_err());
        let snapshot = f.pool.ledger.snapshot(DAY).unwrap();
        assert_eq!(snapshot.incomplete, !not_sent);
        assert_eq!(snapshot.ranges[2].missing, if not_sent { 0 } else { 1 });
    }
}

#[test]
fn midnight_ack_corrects_the_open_attempt_once_or_withdraws_it_before_send() {
    let next = 20_270_101;
    for limited in [false, true] {
        let f = Fixture::new();
        let clock = Arc::clone(&f.clock);
        f.register(advert(A, 1), move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            assert!(emit(Event::StartedOn(DAY)));
            clock.day.store(next, Relaxed);
            if limited {
                finish(emit, Some(Fault::Limited));
            } else {
                assert!(emit(Event::StartedOn(next)));
                assert!(emit(Event::Usage(tokens(10))));
                assert!(emit(Event::StartedOn(DAY)));
                finish(emit, None);
            }
            Ok(())
        });
        assert_eq!(f.dispatch(false, 300, &mut |_| true).is_ok(), !limited);
        let old = f.pool.ledger.snapshot(DAY).unwrap();
        assert!(old.ranges[1].employees.is_empty());
        assert!(!old.incomplete);
        let current = f.pool.ledger.snapshot(next).unwrap();
        if limited {
            // 节点登记独立于调用：拒发不能产生贡献、客户用量或缺失提示。
            let all = &current.ranges[2];
            assert_eq!(all.nodes.len(), 1);
            assert_eq!(all.nodes[0].tokens, Totals::default());
            assert!(all.employees.is_empty());
            assert_eq!(all.missing, 0);
        } else {
            assert_eq!(current.ranges[0].employees[0].tokens, tokens(10));
            assert_eq!(current.ranges[2].nodes[0].tokens, tokens(10));
        }
    }
}

#[test]
fn midnight_queue_and_late_usage_keep_the_actual_start_month() {
    let f = Fixture::new();
    let next = 20_270_101;
    let late = Arc::new(Mutex::new(Uuid::nil()));
    let clock = Arc::clone(&f.clock);
    let attempt = Arc::clone(&late);
    f.register(
        advert(A, 1),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            assert_eq!(job.day, DAY);
            clock.day.store(next, Relaxed);
            *attempt.lock().unwrap() = job.attempt;
            assert!(emit(Event::StartedOn(next)));
            finish(emit, None);
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    let current = f.pool.ledger.snapshot(next).unwrap();
    assert_eq!(
        current.ranges.each_ref().map(|range| range.missing),
        [1, 1, 1]
    );
    assert_eq!(f.pool.ledger.snapshot(DAY).unwrap().ranges[1].missing, 0);
    let attempt = *late.lock().unwrap();
    let reopened = Ledger::open(f._root.path()).unwrap();
    reopened.settle(attempt, A, tokens(10)).unwrap();
    reopened.settle(attempt, A, tokens(20)).unwrap();
    let current = reopened.snapshot(next).unwrap();
    assert!(!current.incomplete);
    for range in &current.ranges {
        assert_eq!(range.employees[0].tokens, tokens(10));
        assert_eq!(range.nodes[0].tokens, tokens(10));
    }
    assert!(reopened.snapshot(DAY).unwrap().ranges[1].employees.is_empty());
}

#[test]
fn pending_registration_keeps_ip_but_routes_only_to_accounted_nodes() {
    for heartbeat in [false, true] {
        let f = Fixture::new();
        let answer = |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            assert!(emit(chunk("answer")));
            finish(emit, None);
            Ok(())
        };
        let other = f.register(advert(B, 1), answer);
        let db = rusqlite::Connection::open(f._root.path().join("sharing-usage.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_node BEFORE INSERT ON nodes BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
        let generation = f.register(advert(A, 1), answer);
        assert!(f.pool.current(A, generation));
        assert!(!f.pool.register(
            Uuid::new_v4(),
            advert(C, 1),
            "192.0.2.1",
            "",
            Arc::new(Script(answer)),
        ));
        assert_eq!(f.pool.available(MODEL), 1);
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
        f.pool.disconnect(B, other);
        db.execute_batch("DROP TRIGGER reject_node").unwrap();
        assert!(f.pool.heartbeat(generation, advert(A, 1)));
        assert_eq!(f.pool.available(MODEL), 0);
        f.clock.seconds.store(10, Relaxed);
        assert!(!f.pool.heartbeat(Uuid::new_v4(), advert(A, 1)));
        assert_eq!(f.pool.available(MODEL), 0);
        if heartbeat {
            assert!(f.pool.heartbeat(generation, advert(A, 1)));
        } else {
            assert!(f.pool.report(
                generation,
                qualified(advert(A, 1), 1, &[(MODEL, MODEL_VERSION, 1)]),
            ));
        }
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    }
}

#[test]
fn failed_attempt_admission_never_releases_node_to_call_upstream() {
    for recovery in [false, true] {
        let f = Fixture::new();
        let sent = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&sent);
        f.register(
            advert(A, 1),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                if recovery && job.body.get("max_tokens").is_none() {
                    finish(emit, Some(Fault::Broken));
                    return Ok(());
                }
                if !emit(Event::Started) {
                    return Err(Fault::Cancelled);
                }
                observed.fetch_add(1, Relaxed);
                assert!(emit(if recovery { recovery::probe_answer() } else { chunk("answer") }));
                assert!(emit(Event::Usage(tokens(8))));
                finish(emit, None);
                Ok(())
            },
        );
        let db = rusqlite::Connection::open(f._root.path().join("sharing-usage.sqlite3")).unwrap();
        if recovery {
            assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
            f.clock.seconds.store(5, Relaxed);
        }
        let table = if recovery { "probe_usage" } else { "attempts" };
        db.execute_batch(&format!(
            "CREATE TRIGGER reject_start BEFORE INSERT ON {table} BEGIN SELECT RAISE(FAIL, 'fixture'); END;"
        ))
        .unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let intake = crate::service_exit::Intake::default();
        let recover = || {
            let handles = f.pool.recover_due(&stop, &intake);
            let count = handles.len();
            for handle in handles {
                handle.join().unwrap();
            }
            count
        };
        if recovery {
            assert_eq!(recover(), 1);
            assert_eq!(f.pool.available(MODEL), 0);
            assert_eq!(recover(), 0);
            f.clock.seconds.fetch_add(1, Relaxed);
            assert_eq!(recover(), 0);
        } else {
            assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Offline));
            assert_eq!(f.pool.available(MODEL), 1);
        }
        assert_eq!(sent.load(Relaxed), 0);
        db.execute_batch("DROP TRIGGER reject_start").unwrap();
        assert!(
            !Ledger::open(f._root.path())
                .unwrap()
                .snapshot(DAY)
                .unwrap()
                .incomplete
        );
        if recovery {
            f.clock.seconds.fetch_add(f.pool.cooldown(A), Relaxed);
            assert_eq!(recover(), 1);
            assert_eq!(f.pool.available(MODEL), 1);
        } else {
            assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
        }
        assert_eq!(sent.load(Relaxed), 1);
    }
}

#[test]
fn missing_finish_distinguishes_node_failure_or_timeout_from_client_cancel() {
    for fault in [Fault::Offline, Fault::Timeout, Fault::Cancelled] {
        let f = Fixture::new();
        let generation = Uuid::new_v4();
        let pool = Arc::downgrade(&f.pool);
        let clock = Arc::clone(&f.clock);
        let client_cancelled = Cell::new(false);
        let calls = AtomicU64::new(0);
        register_verified(
            &f.pool,
            generation,
            advert(A, 1),
            "192.0.2.1",
            "",
            move |_: Job, emit: &mut Emit<'_>, cancel: &Cancel<'_>| {
                start(emit);
                if calls.fetch_add(1, Relaxed) == 0 {
                    finish(emit, None);
                    return Ok(());
                }
                assert_eq!(
                    emit(chunk("before interruption")),
                    fault != Fault::Cancelled
                );
                match fault {
                    Fault::Offline => pool.upgrade().unwrap().disconnect(A, generation),
                    Fault::Timeout => {
                        // 保持租约有效，只有已发出正文后的空闲阶段超时。
                        for seconds in [25, 50, 75, 100, 120] {
                            clock.seconds.store(seconds, Relaxed);
                            assert!(pool.upgrade().unwrap().heartbeat(generation, advert(A, 1)));
                        }
                    }
                    _ => (),
                }
                assert!(cancel());
                Err(Fault::Cancelled)
            },
        );
        assert_eq!(f.dispatch(true, 300, &mut |_| true), Ok(()));
        let result = f.pool.dispatch(
            EMPLOYEE,
            Uuid::new_v4(),
            ClientResponse::new(&json!({"model":MODEL,"stream":true})),
            f.clock.now() + Duration::from_secs(300),
            &mut |_| {
                if fault == Fault::Cancelled {
                    client_cancelled.set(true);
                    false
                } else {
                    true
                }
            },
            &|| client_cancelled.get(),
        );
        assert_eq!(result, Err(fault));
        assert_eq!(
            f.pool.rows().1[0].metrics[0].success,
            if fault == Fault::Cancelled {
                "100.0%"
            } else {
                "50.0%"
            }
        );
    }
}

#[test]
fn terminal_rejection_survives_phase_timeout_but_not_total_deadline() {
    let oversized = Fault::TooLarge(super::super::InputLimit::Unknown);
    let rate = Fault::Rate(Some(15));
    for (fault, deadline, expected) in [
        (oversized, 500, oversized),
        (rate, 500, rate),
        (rate, super::super::FIRST_OUTPUT_LIMIT.as_secs(), Fault::Deadline),
    ] {
        let f = Fixture::new();
        let pool = Arc::downgrade(&f.pool);
        let clock = Arc::clone(&f.clock);
        let generation = Uuid::new_v4();
        register_verified(
            &f.pool,
            generation,
            advert(A, 1),
            "192.0.2.1",
            "",
            move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                start(emit);
                let pool = pool.upgrade().unwrap();
                for seconds in (0..=super::super::FIRST_OUTPUT_LIMIT.as_secs()).step_by(10) {
                    clock.seconds.store(seconds, Relaxed);
                    assert!(pool.heartbeat(generation, advert(A, 1)));
                }
                let _ = emit(Event::Finished(Sample::default(), Some(fault)));
                Ok(())
            },
        );
        f.register(advert(B, 1), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
            panic!("已知拒绝不能制造另一份请求");
        });
        assert_eq!(f.dispatch(false, deadline, &mut |_| true), Err(expected));
        assert_eq!(f.pool.cooldown(A), 0);
    }
}

// CS-07/CS-16：握手失败发生在 Started 之前。单机冷却时不能把连接故障改报为满载。
#[test]
fn pre_send_failure_is_not_capacity_exhaustion() {
    let f = Fixture::new();
    f.register(
        advert(A, 2),
        |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            finish(emit, Some(Fault::Offline));
            Ok(())
        },
    );
    for _ in 0..2 {
        let fault = f.dispatch(true, 300, &mut |_| true).unwrap_err();
        assert_eq!(fault, Fault::Offline);
        assert_eq!(fault.status(), 503);
    }
    let (summary, rows) = f.pool.rows();
    assert!(summary.contains("请求 2｜分发 1｜上游尝试 0"));
    assert_eq!(rows[0].reason, Fault::Offline.message());
    assert_eq!(rows[0].cooldown, 5);
}

#[test]
fn uncommitted_auth_without_refresh_never_retries_same_node() {
    for transport_only in [false, true] {
        let f = Fixture::new();
        f.register(
            advert(A, 1),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                assert!(!job.retry);
                start(emit);
                assert!(emit(chunk("discard this response")));
                if transport_only {
                    Err(Fault::Auth)
                } else {
                    finish(emit, Some(Fault::Auth));
                    Ok(())
                }
            },
        );
        f.register(advert(B, 1), |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            assert!(!job.retry);
            start(emit);
            assert!(emit(chunk("standby")));
            finish(emit, None);
            Ok(())
        });
        let mut output = Vec::new();
        assert_eq!(f.dispatch(false, 10, &mut |value| {
            output.push(value);
            true
        }), Ok(()));
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["choices"][0]["delta"]["content"], "standby");
        let (summary, rows) = f.pool.rows();
        assert!(summary.contains("原机重试 0｜换机 1｜成功 1"));
        let failed = rows.iter().find(|row| row.id == A.to_string()).unwrap();
        assert_eq!(failed.reason, Fault::RefreshFailed.message());
    }
}

#[test]
fn transport_denial_invalidates_the_grant_even_without_a_finished_event() {
    let f = Fixture::new();
    f.register(advert(A, 1), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
        Err(Fault::Forbidden)
    });
    assert_eq!(f.dispatch(true, 10, &mut |_| panic!("denied request produced output")),
        Err(Fault::Forbidden));
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.dispatch(true, 10, &mut |_| panic!("denied grant was reused")), Err(Fault::Busy));
    let (_, rows) = f.pool.rows();
    assert_eq!(rows[0].reason, Fault::Forbidden.message());
    assert_eq!(rows[0].cooldown, 0);
}

#[test]
fn finished_frame_is_judged_at_arrival_but_disconnected_inflight_output_is_discarded() {
    let f = Fixture::new();
    let clock = Arc::clone(&f.clock);
    f.register(advert(A, 1), move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
        start(emit);
        assert!(emit(chunk("completed")));
        finish(emit, None);
        clock.seconds.store(181, Relaxed);
        // A completed response is not replaced by a later transport error or expired lease.
        Err(Fault::Offline)
    });
    let mut output = Vec::new();
    assert_eq!(f.dispatch(false, 300, &mut |value| {
        output.push(value);
        true
    }), Ok(()));
    assert_eq!(output[0]["choices"][0]["delta"]["content"], "completed");

    let f = Fixture::new();
    let pool = Arc::downgrade(&f.pool);
    let generation = Uuid::new_v4();
    register_verified(
        &f.pool,
        generation,
        advert(A, 1),
        "192.0.2.1",
        "",
        move |_: Job, emit: &mut Emit<'_>, cancel: &Cancel<'_>| {
            start(emit);
            assert!(emit(chunk("not committed")));
            pool.upgrade().unwrap().disconnect(A, generation);
            assert!(!emit(chunk("from a disconnected generation")));
            assert!(cancel());
            Ok(())
        },
    );
    f.register(advert(B, 1), |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
        start(emit);
        assert!(emit(chunk("live node")));
        finish(emit, None);
        Ok(())
    });
    output.clear();
    assert_eq!(f.dispatch(false, 10, &mut |value| {
        output.push(value);
        true
    }), Ok(()));
    assert_eq!(output.len(), 1);
    assert_eq!(output[0]["choices"][0]["delta"]["content"], "live node");
}

#[test]
fn many_small_deltas_complete_without_replaying_on_another_node() {
    let f = Fixture::new();
    f.register(advert(A, 1), |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
        start(emit);
        for _ in 0..32_769 {
            if !emit(chunk("文")) {
                return Ok(());
            }
        }
        assert!(emit(Event::Chunk(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}))));
        assert!(emit(Event::Chunk(json!({"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":32769}}))));
        finish(emit, None);
        Ok(())
    });
    f.register(advert(B, 1), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
        panic!("完整回答不能换机重放")
    });
    let mut answer = crate::sharing::gateway::Aggregator::default();
    assert_eq!(f.dispatch(false, 300, &mut |value| {
        answer.push(&value).unwrap();
        true
    }), Ok(()));
    let result = answer.finish(Uuid::new_v4(), MODEL).unwrap();
    assert_eq!(result["choices"][0]["message"]["content"], "文".repeat(32_769));
    assert_eq!(result["choices"][0]["finish_reason"], "stop");
    assert_eq!(result["usage"]["total_tokens"], 32_771);
}

#[test]
fn cancellation_while_flushing_buffered_output_never_counts_a_success() {
    for deadline_during_flush in [false, true] {
        let f = Fixture::new();
        f.register(advert(A, 1), |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            start(emit);
            assert!(emit(chunk("first")));
            assert!(emit(chunk("second")));
            finish(emit, None);
            Ok(())
        });
        let mut forwarded = Vec::new();
        let result = f.dispatch(false, 15, &mut |value| {
            forwarded.push(value);
            if deadline_during_flush {
                f.clock.seconds.store(15, Relaxed);
            }
            deadline_during_flush
        });
        assert_eq!(
            result,
            Err(if deadline_during_flush { Fault::Deadline } else { Fault::Cancelled })
        );
        assert_eq!(forwarded.len(), 1);
        assert_eq!(forwarded[0]["choices"][0]["delta"]["content"], "firstsecond");
        assert!(f.pool.rows().0.ends_with("换机 0｜成功 0"));
        assert_eq!(f.pool.available(MODEL), 1);
    }
}

#[test]
fn status_ignores_stale_reports_and_keeps_live_rows_when_metrics_storage_fails() {
    let f = Fixture::new();
    let mut a = advert(A, 2);
    let generation = f.register(a.clone(), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
        panic!("status changes must not dispatch requests")
    });
    assert!(!f.pool.heartbeat(generation, advert(B, 1)));
    a.ready = false;
    assert!(f.pool.report(generation, qualified(a.clone(), 2, &[(MODEL, MODEL_VERSION, 1)])));
    let mut stale = a.clone();
    stale.ready = true;
    assert!(f.pool.report(generation, qualified(stale, 1, &[(MODEL, MODEL_VERSION, 1)])));
    let (_, rows) = f.pool.rows();
    assert!(!rows[0].ready);
    assert_eq!(rows[0].state, "未就绪");
    assert_eq!(rows[0].reason, "节点未报告就绪");

    a.ready = true;
    a.old_load = 2;
    assert!(f.pool.heartbeat(generation, a));
    let db = rusqlite::Connection::open(f._root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch("DROP VIEW node_stats").unwrap();
    let (summary, rows) = f.pool.rows();
    assert!(summary.contains("性能统计暂不可用"));
    assert_eq!(rows[0].state, "已满载");
    assert_eq!(rows[0].load, "2/2");
    assert_eq!(rows[0].metrics[0].speed, "—");
}

#[test]
fn a_replaced_catalog_version_cannot_be_used_by_an_inflight_retry() {
    let f = Fixture::new();
    let pool = Arc::downgrade(&f.pool);
    f.register(advert(A, 1), move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
        assert!(!job.retry, "a new generation of the same model requires new dispatch");
        start(emit);
        assert!(emit(Event::Refreshing));
        pool.upgrade().unwrap().set_catalog(&catalog(&[(MODEL, OTHER_VERSION)]));
        finish(emit, Some(Fault::Auth));
        Ok(())
    });
    assert_eq!(
        f.dispatch(false, 60, &mut |_| panic!("a stale attempt published output")),
        Err(Fault::Busy)
    );
    assert_eq!(f.pool.available(MODEL), 0);
    assert!(f.pool.rows().0.contains("原机重试 0"));
}

#[test]
fn a_stream_that_already_committed_rejects_in_place_refresh() {
    let f = Fixture::new();
    f.register(advert(A, 1), |job: Job, emit: &mut Emit<'_>, cancel: &Cancel<'_>| {
        assert!(!job.retry);
        start(emit);
        assert!(emit(chunk("committed")));
        assert!(!emit(Event::Refreshing));
        assert!(cancel());
        Ok(())
    });
    f.register(advert(B, 1), |_: Job, _: &mut Emit<'_>, _: &Cancel<'_>| {
        panic!("a committed stream must not replay on a different node")
    });
    let mut values = Vec::new();
    assert_eq!(
        f.dispatch(true, 30, &mut |value| {
            values.push(value);
            true
        }),
        Err(Fault::Auth)
    );
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["choices"][0]["delta"]["content"], "committed");
}

#[test]
fn streaming_usage_is_forwarded_only_when_requested_and_present() {
    let f = Fixture::new();
    f.register(advert(A, 1), |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
        start(emit);
        assert!(emit(chunk("text")));
        assert!(emit(Event::Chunk(json!({"choices": [], "usage": null}))));
        assert!(emit(Event::Chunk(json!({"choices": [], "usage": {"total_tokens":7}}))));
        finish(emit, None);
        Ok(())
    });
    let mut results = Vec::new();
    for include_usage in [false, true] {
        results.clear();
        assert_eq!(
            f.pool.dispatch(
                EMPLOYEE,
                Uuid::new_v4(),
                ClientResponse::new(&json!({"model": MODEL, "stream": true, "stream_options": {"include_usage": include_usage}})),
                f.clock.now() + Duration::from_secs(1),
                &mut |value| {
                    results.push(value);
                    true
                },
                &|| false,
            ),
            Ok(())
        );
        assert_eq!(results.len(), 1 + usize::from(include_usage));
        assert_eq!(results[0]["choices"][0]["delta"]["content"], "text");
        if include_usage {
            assert_eq!(results[1]["usage"]["total_tokens"], 7);
        }
    }
}

#[test]
fn busy_fallback_keeps_the_previous_gateway_failure() {
    let f = Fixture::new();
    let cause = Fault::Gateway(crate::sharing::transport::ConnectFault::UnknownIssuer);
    let calls = Arc::new(AtomicI32::new(0));
    for id in [A, B] {
        let calls = Arc::clone(&calls);
        f.register(
            advert(id, 1),
            move |_: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                let fault = if calls.fetch_add(1, Relaxed) == 0 {
                    cause
                } else {
                    Fault::Busy
                };
                finish(emit, Some(fault));
                Ok(())
            },
        );
    }
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(cause));
    assert_eq!(calls.load(Relaxed), 2);
}
