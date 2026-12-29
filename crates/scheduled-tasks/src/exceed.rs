//! ST-07. The selection is bound to one window lifetime. Never replay missed ticks.
#[cfg(windows)]
mod native;
use crate::storage;
#[cfg(windows)]
pub use native::capture;
use rusqlite::{Connection, OptionalExtension};
use std::time::{Duration, Instant};

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Target {
    root: usize,
    window: usize,
    pid: u32,
    created: u64,
    title: String,
    width: i32,
    height: i32,
    x: i16,
    y: i16,
}

fn matches_session(title: &str, path: &str) -> bool {
    let executable = path.rsplit(['\\', '/']).next().unwrap_or_default();
    executable.eq_ignore_ascii_case("HDPClient.exe")
        && matches!(
            title.trim_end().rsplit_once(" - "),
            Some((_, "Exceed onDemand Client" | "Exceed onDeman"))
        )
}

impl Target {
    pub fn label(&self) -> String {
        format!("{}  ({}, {})", self.title, self.x, self.y)
    }

    fn inside(&self) -> bool {
        self.x >= 0
            && self.y >= 0
            && i32::from(self.x) < self.width
            && i32::from(self.y) < self.height
    }
}

type Result<T> = std::result::Result<T, String>;
const DB_ERROR: &str = "无法读写 Exceed 试验记录";

fn selected(db: &Connection) -> Result<Option<(i64, Target)>> {
    let row = db
        .query_row("SELECT id,target FROM exceed_trial", [], |r| {
            Ok((r.get(0)?, r.get::<_, String>(1)?))
        })
        .optional()
        .map_err(|_| DB_ERROR)?;
    row.map(|(id, json)| {
        serde_json::from_str(&json)
            .map(|target| (id, target))
            .map_err(|_| "选点记录损坏，请停用后重新选点".to_owned())
    })
    .transpose()
}

fn change(db: &mut Connection, target: Option<&Target>) -> Result<()> {
    let tx = db.transaction().map_err(|_| DB_ERROR)?;
    tx.execute("DELETE FROM exceed_trial", [])
        .map_err(|_| DB_ERROR)?;
    if let Some(target) = target {
        let json = serde_json::to_string(target).map_err(|_| DB_ERROR)?;
        tx.execute("INSERT INTO exceed_trial(target) VALUES (?)", [json])
            .map_err(|_| DB_ERROR)?;
    }
    tx.commit().map_err(|_| DB_ERROR.into())
}

#[cfg(windows)]
pub fn configure(target: Option<&Target>) -> Result<()> {
    configure_with(target, crate::ensure_started, native::validate)
}

#[cfg(windows)]
fn configure_with(
    target: Option<&Target>,
    ensure: impl FnOnce() -> Result<()>,
    validate: impl FnOnce(&Target) -> std::result::Result<(), &'static str>,
) -> Result<()> {
    if let Some(t) = target {
        ensure()?;
        validate(t).map_err(str::to_owned)?;
    }
    change(&mut storage::open()?, target)
}

pub struct Report {
    pub active: Option<String>,
    pub events: Vec<(i64, String)>,
}

pub fn report() -> Result<Report> {
    let db = storage::open()?;
    let active = selected(&db)?.map(|(_, t)| t.label());
    let mut stmt = db
        .prepare("SELECT at,result FROM exceed_events ORDER BY id DESC LIMIT 24")
        .map_err(|_| DB_ERROR)?;
    let events = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|_| DB_ERROR)?
        .collect::<rusqlite::Result<_>>()
        .map_err(|_| DB_ERROR)?;
    Ok(Report { active, events })
}

#[derive(Default)]
struct Timer {
    next: Option<(i64, Instant)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Due {
    /// 尚未到期，继续等待。
    Wait,
    /// 到期且未迟到过多，可以投递。
    Fire,
    /// 迟到超过容差，本次跳过；附带迟到秒数。
    Late(u64),
}

impl Timer {
    fn due(&mut self, now: Instant, id: i64, locked: bool) -> Due {
        const INTERVAL: Duration = Duration::from_secs(60);
        if !locked {
            self.next = None;
            return Due::Wait;
        }
        match self.next {
            Some((key, at)) if key == id && now < at => Due::Wait,
            previous => {
                self.next = Some((id, now + INTERVAL));
                match previous {
                    Some((key, at)) if key == id => {
                        let late = now.duration_since(at);
                        let remainder = Duration::new(late.as_secs() % INTERVAL.as_secs(), late.subsec_nanos());
                        self.next = Some((id, now + (INTERVAL - remainder)));
                        if remainder < Duration::from_secs(5) {
                            Due::Fire
                        } else {
                            Due::Late(late.as_secs())
                        }
                    }
                    _ => Due::Wait,
                }
            }
        }
    }
}

fn record(db: &Connection, message: &str) -> Result<()> {
    db.execute(
        "INSERT INTO exceed_events(at,result) VALUES (?,?)",
        rusqlite::params![storage::now(), message],
    )
    .map_err(|_| DB_ERROR)?;
    db.execute(
        "DELETE FROM exceed_events WHERE id <= (SELECT max(id)-24 FROM exceed_events)",
        [],
    )
    .map_err(|_| DB_ERROR)?;
    Ok(())
}

#[derive(Default)]
pub(crate) struct Monitor {
    #[cfg(windows)]
    db: storage::PollDb,
    #[cfg(windows)]
    last: Option<Instant>,
    timer: Timer,
    unknown: bool,
}

impl Monitor {
    #[cfg(windows)]
    pub(crate) fn poll(&mut self) {
        self.poll_at(Instant::now(), native::locked, native::click);
    }

    #[cfg(windows)]
    fn poll_at(
        &mut self,
        now: Instant,
        state: impl FnOnce() -> Option<bool>,
        click: impl FnOnce(&Target) -> &'static str,
    ) {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return;
        }
        self.last = Some(now);
        let mut db = std::mem::take(&mut self.db);
        let result = db.with(|conn| self.tick(conn, now, state, click));
        self.db = db;
        if result.is_err() {
            self.timer.next = None;
            tracing::warn!("Exceed 试验状态读取或记录失败");
        }
    }

    fn tick(
        &mut self,
        db: &mut Connection,
        now: Instant,
        state: impl FnOnce() -> Option<bool>,
        send: impl FnOnce(&Target) -> &'static str,
    ) -> Result<()> {
        let Some((id, target)) = selected(db)? else {
            self.timer.next = None;
            self.unknown = false;
            return Ok(());
        };
        let locked = state();
        let running = self.timer.next.is_some_and(|(key, _)| key == id);
        match locked {
            None if !self.unknown => record(db, "跳过：锁屏状态未知，计时已清零")?,
            Some(true) if !running => record(db, "已检测到锁屏，每满 1 分钟尝试点击一次")?,
            Some(false) if running => record(db, "已解锁，计时清零")?,
            _ => {}
        }
        self.unknown = locked.is_none();
        match self.timer.due(now, id, locked == Some(true)) {
            Due::Fire => {
                // Serialize dispatch with disable/reselection in the GUI.
                let tx = db
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|_| DB_ERROR)?;
                if selected(&tx)? == Some((id, target.clone())) {
                    record(&tx, send(&target))?;
                }
                tx.commit().map_err(|_| DB_ERROR)?;
            }
            Due::Late(seconds) => record(
                db,
                &format!("跳过：错过本次到期（迟到 {seconds} 秒），等待下一整分钟"),
            )?,
            Due::Wait => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn st07_hdp_short_title() {
        let short = " host:24 - SingleScreen.cfg - user - Exceed onDeman";
        let path = r"C:\Apps\HDPClient.exe";
        assert!(matches_session(short, path));
        assert!(matches_session(&format!("{short}d Client"), path));
        assert!(matches_session(short, "hdpclient.EXE"));
        assert!(!matches_session(short, "OtherHDPClient.exe"));
        assert!(!matches_session("editor - Exceed onDeman.txt", path));
        assert!(!matches_session("Exceed onDeman", path));
    }

    #[test]
    fn st07_hourly_reset_and_no_catch_up() {
        let start = Instant::now();
        let mut t = Timer::default();
        let mut tick =
            |s, id, locked| t.due(start + Duration::from_secs(s), id, locked) == Due::Fire;
        for s in 0..=7500 {
            assert_eq!(tick(s, 1, true), s > 0 && s % 60 == 0, "第 {s} 秒");
        }
        // ST-07：第 59 秒解锁，重新锁屏后必须再等满一分钟。
        assert!(!tick(7559, 1, false));
        assert!(!tick(7560, 1, true));
        assert!(!tick(7619, 1, true));
        assert!(tick(7620, 1, true));
        assert!(!tick(7680, 2, true));
        assert!(!tick(7746, 2, true), "迟到不补发");
        assert!(!tick(7799, 2, true));
        assert!(tick(7800, 2, true), "跳过后仍按本段锁屏的整分钟触发");
        assert!(tick(7862, 2, true), "容差内允许投递");
        assert!(tick(7920, 2, true), "容差内迟到也不推迟节拍");
    }

    #[test]
    fn st07_lock_only_dispatch_and_log() -> Result<()> {
        let mut db = Connection::open_in_memory().map_err(|_| DB_ERROR)?;
        db.execute_batch(include_str!("schema.sql"))
            .map_err(|_| DB_ERROR)?;
        let mut monitor = Monitor::default();
        let start = Instant::now();
        let target = Target {
            root: 1,
            window: 2,
            pid: 3,
            created: 4,
            title: "test".into(),
            width: 80,
            height: 60,
            x: 1,
            y: 2,
        };
        change(&mut db, Some(&target))?;
        let mut sent = Vec::new();
        for (s, locked) in [
            (0, Some(true)),
            (59, Some(true)),
            (60, Some(true)),
            (120, Some(true)),
            (125, Some(true)),
            (180, None),
            (181, Some(true)),
            (240, Some(true)),
            (241, Some(true)),
            (242, Some(false)),
            (243, Some(true)),
            (303, Some(true)),
        ] {
            if s == 303 {
                change(&mut db, None)?;
            }
            monitor.tick(
                &mut db,
                start + Duration::from_secs(s),
                || locked,
                |actual| {
                    assert_eq!(&target, actual);
                    sent.push(s);
                    "模拟投递"
                },
            )?;
        }
        assert_eq!(sent, [60, 120, 241]);
        let mut stmt = db
            .prepare("SELECT result FROM exceed_events ORDER BY id")
            .map_err(|_| DB_ERROR)?;
        let events = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|_| DB_ERROR)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| DB_ERROR)?;
        let started = "已检测到锁屏，每满 1 分钟尝试点击一次";
        assert_eq!(
            events,
            [
                started,
                "模拟投递",
                "模拟投递",
                "跳过：锁屏状态未知，计时已清零",
                started,
                "模拟投递",
                "已解锁，计时清零",
                started,
            ]
        );
        Ok(())
    }

    #[test]
    fn f30_late_due_records_skip_reason() -> Result<()> {
        let mut db = Connection::open_in_memory().map_err(|_| DB_ERROR)?;
        db.execute_batch(include_str!("schema.sql"))
            .map_err(|_| DB_ERROR)?;
        let mut monitor = Monitor::default();
        let start = Instant::now();
        let target = Target {
            root: 1,
            window: 2,
            pid: 3,
            created: 4,
            title: "test".into(),
            width: 80,
            height: 60,
            x: 1,
            y: 2,
        };
        change(&mut db, Some(&target))?;
        let mut sent = Vec::new();
        monitor.tick(&mut db, start, || Some(true), |_| "模拟投递")?;
        // 到期后迟到 6 秒才处理：不点击，但必须记录跳过原因。
        monitor.tick(
            &mut db,
            start + Duration::from_secs(66),
            || Some(true),
            |_| {
                sent.push(66);
                "不应投递"
            },
        )?;
        assert!(sent.is_empty(), "迟到超过 5 秒时不得点击");
        let mut stmt = db
            .prepare("SELECT result FROM exceed_events ORDER BY id")
            .map_err(|_| DB_ERROR)?;
        let events = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|_| DB_ERROR)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| DB_ERROR)?;
        drop(stmt);
        assert!(
            events
                .iter()
                .any(|event| event.contains("跳过") && event.contains("迟到 6 秒")),
            "迟到跳过须记录原因，实际 {events:?}"
        );
        // 跳过不补发，也不推迟本段锁屏的下一次整分钟投递。
        monitor.tick(
            &mut db,
            start + Duration::from_secs(119),
            || Some(true),
            |_| {
                sent.push(119);
                "不应投递"
            },
        )?;
        monitor.tick(
            &mut db,
            start + Duration::from_secs(120),
            || Some(true),
            |_| {
                sent.push(120);
                "模拟投递"
            },
        )?;
        assert_eq!(sent, [120]);
        Ok(())
    }

    #[test]
    fn st07_replace_disable_and_bound_history() -> Result<()> {
        let mut db = Connection::open_in_memory().map_err(|_| DB_ERROR)?;
        db.execute_batch(include_str!("schema.sql"))
            .map_err(|_| DB_ERROR)?;
        assert!(selected(&db)?.is_none());
        let mut t = Target {
            root: 1,
            window: 2,
            pid: 3,
            created: 4,
            title: String::new(),
            width: 10,
            height: 20,
            x: 10,
            y: 0,
        };
        assert!(!t.inside());
        t.x = 9;
        assert!(t.inside());
        change(&mut db, Some(&t))?;
        let old = selected(&db)?;
        assert_eq!(old.as_ref().map(|v| &v.1), Some(&t));
        change(&mut db, Some(&t))?;
        assert_ne!(selected(&db)?, old);
        change(&mut db, None)?;
        assert!(selected(&db)?.is_none());
        for _ in 0..30 {
            record(&db, "跳过")?;
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM exceed_events", [], |r| r
                .get::<_, i64>(0))
                .map_err(|_| DB_ERROR)?,
            24
        );
        Ok(())
    }

    #[test]
    fn target_label_and_inside_edges() {
        let mut target = Target {
            root: 1,
            window: 2,
            pid: 3,
            created: 4,
            title: "会话".into(),
            width: 10,
            height: 20,
            x: 3,
            y: 4,
        };
        assert_eq!(target.label(), "会话  (3, 4)");
        for (x, y, expected) in [
            (0, 0, true),
            (9, 19, true),
            (10, 19, false),
            (9, 20, false),
            (-1, 0, false),
            (0, -1, false),
        ] {
            target.x = x;
            target.y = y;
            assert_eq!(target.inside(), expected, "({x}, {y})");
        }
    }

    #[test]
    fn tick_without_selection_or_with_unknown_lock_state() -> Result<()> {
        let mut db = Connection::open_in_memory().map_err(|_| DB_ERROR)?;
        db.execute_batch(include_str!("schema.sql"))
            .map_err(|_| DB_ERROR)?;
        let start = Instant::now();
        let mut monitor = Monitor::default();
        monitor.timer.next = Some((1, start));
        monitor.unknown = true;
        monitor.tick(&mut db, start, || None, |_| "不应投递")?;
        assert!(monitor.timer.next.is_none());
        assert!(!monitor.unknown);

        let target = Target {
            root: 1,
            window: 2,
            pid: 3,
            created: 4,
            title: "test".into(),
            width: 80,
            height: 60,
            x: 1,
            y: 2,
        };
        change(&mut db, Some(&target))?;
        monitor.tick(&mut db, start, || None, |_| "不应投递")?;
        monitor.tick(
            &mut db,
            start + Duration::from_secs(10),
            || None,
            |_| "不应投递",
        )?;
        let count: i64 = db
            .query_row("SELECT count(*) FROM exceed_events", [], |r| r.get(0))
            .map_err(|_| DB_ERROR)?;
        assert_eq!(count, 1, "未知锁屏只记录一次，随后计时清零");
        assert!(monitor.unknown);
        Ok(())
    }

    #[test]
    fn corrupt_selection_report_and_disable() -> Result<()> {
        let _root = crate::storage::TestStateRoot::new();
        let mut db = storage::open()?;
        db.execute("INSERT INTO exceed_trial(target) VALUES('{bad')", [])
            .map_err(|_| DB_ERROR)?;
        match selected(&db) {
            Err(error) => assert_eq!(error, "选点记录损坏，请停用后重新选点"),
            Ok(_) => panic!("损坏选点必须报错"),
        }
        let target = Target {
            root: 1,
            window: 2,
            pid: 3,
            created: 4,
            title: "test".into(),
            width: 80,
            height: 60,
            x: 1,
            y: 2,
        };
        change(&mut db, Some(&target))?;
        drop(db);
        record(&storage::open()?, "手工事件")?;
        let current = report()?;
        assert_eq!(current.active.as_deref(), Some(target.label().as_str()));
        assert_eq!(
            current.events.first().map(|event| event.1.as_str()),
            Some("手工事件")
        );
        #[cfg(windows)]
        {
            configure(None)?;
            assert!(report()?.active.is_none());
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn rejects_reselection_if_host_or_target_fails_and_restarts_timer_after_database_error(
    ) -> Result<()> {
        let _root = storage::TestStateRoot::new();
        let target = Target {
            root: 1,
            window: 2,
            pid: 3,
            created: 4,
            title: "原会话".into(),
            width: 80,
            height: 60,
            x: 1,
            y: 2,
        };
        configure_with(Some(&target), || Ok(()), |_| Ok(()))?;
        let replacement = Target {
            title: "新会话".into(),
            ..target.clone()
        };
        assert_eq!(
            configure_with(
                Some(&replacement),
                || Err("后台不可用".into()),
                |_| unreachable!()
            ),
            Err("后台不可用".into())
        );
        assert_eq!(
            configure_with(Some(&replacement), || Ok(()), |_| Err("窗口已变化")),
            Err("窗口已变化".into())
        );
        assert_eq!(report()?.active.as_deref(), Some("原会话  (1, 2)"));
        let mut monitor = Monitor::default();
        let now = Instant::now();
        let never_send = |_: &Target| panic!("未满足点击条件不得投递点击");
        monitor.poll_at(now, || Some(true), never_send);
        monitor.poll_at(
            now + Duration::from_millis(500),
            || panic!("轮询不足一秒不查询"),
            never_send,
        );
        let db = storage::open()?;
        let saved = serde_json::to_string(&target).map_err(|_| DB_ERROR)?;
        db.execute("UPDATE exceed_trial SET target='损坏'", [])
            .map_err(|_| DB_ERROR)?;
        monitor.poll_at(now + Duration::from_secs(59), || unreachable!(), never_send);
        db.execute("UPDATE exceed_trial SET target=?1", [saved])
            .map_err(|_| DB_ERROR)?;
        monitor.poll_at(now + Duration::from_secs(60), || Some(true), never_send);
        monitor.poll_at(
            now + Duration::from_secs(120),
            || Some(true),
            |observed| {
                assert_eq!(observed, &target);
                "本地投递成功"
            },
        );
        assert_eq!(
            report()?.events.first().map(|event| event.1.as_str()),
            Some("本地投递成功")
        );
        Ok(())
    }
}
