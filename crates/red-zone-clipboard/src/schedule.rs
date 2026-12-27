use std::time::{Duration, Instant};

use jchtools_welink_forwarding::greene_trans::CLIPBOARD_UPLOAD_INTERVAL as WINDOW;
const BUSY_LIMIT: Duration = Duration::from_secs(1);
const BUSY_POLL: Duration = Duration::from_millis(100);

struct Pending {
    sequence: u32,
    due: Instant,
    busy_retry: Option<(Instant, Instant)>,
}

/// 记录剪贴板序号，不缓存剪贴板正文。等待、上传与重试期间始终只有一个待发位置。
#[derive(Default)]
pub(super) struct Schedule {
    seen: Option<u32>,
    pending: Option<Pending>,
    last_attempt: Option<Instant>,
}

impl Schedule {
    pub(super) fn observe(&mut self, sequence: u32, now: Instant) -> bool {
        if self.seen == Some(sequence) {
            return false;
        }
        self.seen = Some(sequence);
        if let Some(pending) = self.pending.as_mut().filter(|item| now < item.due) {
            pending.sequence = sequence;
        } else {
            self.pending = Some(Pending {
                sequence,
                due: now + WINDOW,
                busy_retry: None,
            });
        }
        true
    }

    pub(super) fn next(&self) -> Option<(u32, Instant)> {
        self.pending.as_ref().map(|pending| {
            let due = pending.busy_retry.map_or(pending.due, |(next, _)| next);
            let due = self.last_attempt.map_or(due, |last| due.max(last + WINDOW));
            (pending.sequence, due)
        })
    }

    pub(super) fn is_current(&self, sequence: u32) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.sequence == sequence)
    }

    pub(super) fn retry_busy(&mut self, sequence: u32, now: Instant) -> bool {
        let Some(pending) = self
            .pending
            .as_mut()
            .filter(|item| item.sequence == sequence)
        else {
            return false;
        };
        let until = pending.busy_retry.map_or(now + BUSY_LIMIT, |(_, until)| until);
        if now >= until {
            self.pending = None;
            return false;
        }
        pending.busy_retry = Some(((now + BUSY_POLL).min(until), until));
        true
    }

    pub(super) fn consume(&mut self, sequence: u32) -> bool {
        if !self.is_current(sequence) {
            return false;
        }
        self.pending = None;
        true
    }

    pub(super) fn begin_attempt(&mut self, sequence: u32, now: Instant) -> bool {
        if !self
            .next()
            .is_some_and(|(latest, due)| latest == sequence && now >= due)
        {
            return false;
        }
        self.pending = None;
        self.last_attempt = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_after_expired_window_gets_its_own_window_during_upload() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut schedule = Schedule::default();
        assert!(schedule.observe(1, at(0)));
        assert!(schedule.begin_attempt(1, at(5)));
        assert!(schedule.observe(2, at(6)));
        assert!(schedule.observe(3, at(14)));
        assert!(!schedule.begin_attempt(3, at(15)));
        assert_eq!(schedule.next(), Some((3, at(19))));
        assert!(schedule.begin_attempt(3, at(19)));
    }

    #[test]
    fn rcb_03_fixed_five_second_window_sends_the_last_copy() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut queue = Schedule::default();
        assert!(queue.observe(17, at(0)));
        assert!(!queue.observe(17, at(1)));
        assert!(queue.observe(18, at(2)));
        assert!(queue.observe(19, at(4)));
        assert_eq!(queue.next(), Some((19, at(5))));
        assert!(!queue.begin_attempt(19, at(4)));
        assert!(!queue.begin_attempt(18, at(5)));
        assert!(queue.begin_attempt(19, at(5)));
        assert!(!queue.observe(19, at(6)));
        assert_eq!(queue.next(), None);
    }

    #[test]
    fn rcb_02_rcb_03_busy_content_cannot_displace_new_copy_or_replay() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut queue = Schedule::default();
        assert!(queue.observe(20, now));
        assert!(queue.begin_attempt(20, at(5)));
        assert!(queue.observe(21, at(6)));
        assert!(queue.observe(22, at(7)));
        assert_eq!(queue.next(), Some((22, at(11))));
        assert!(queue.retry_busy(22, at(11)));
        assert!(queue.observe(23, at(11) + Duration::from_millis(25)));
        assert!(!queue.consume(22));
        assert!(queue.consume(23)); // 最新项即使被判为不支持，也不能退回发 22。
        assert_eq!(queue.next(), None);
        assert!(queue.observe(24, at(12)));
        assert!(queue.retry_busy(24, at(17)));
        assert!(!queue.retry_busy(24, at(18)));
        assert_eq!(queue.next(), None);
        assert!(!queue.observe(24, at(19)));
    }

    #[test]
    fn empty_schedule_rejects_consume_retry_and_attempt() {
        let now = Instant::now();
        let mut queue = Schedule::default();
        assert_eq!(queue.next(), None);
        assert!(!queue.is_current(1));
        assert!(!queue.consume(1));
        assert!(!queue.retry_busy(1, now));
        assert!(!queue.begin_attempt(1, now + WINDOW));
    }

    #[test]
    fn busy_retry_expires_exactly_at_its_limit() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut queue = Schedule::default();
        assert!(queue.observe(30, at(0)));
        assert!(queue.begin_attempt(30, at(5)));
        assert!(queue.observe(31, at(5)));
        assert!(queue.retry_busy(31, at(11)));
        // 下一次重试不晚于占用上限：本次先按 100ms 后重试。
        assert_eq!(
            queue.next(),
            Some((31, at(11) + Duration::from_millis(100)))
        );
        assert!(queue.retry_busy(31, at(11) + Duration::from_millis(999)));
        assert!(!queue.retry_busy(31, at(12)));
        assert_eq!(queue.next(), None);
        assert!(!queue.is_current(31));
    }

    #[test]
    fn consumed_sequence_is_never_replayed_and_new_copy_resets_busy() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut queue = Schedule::default();
        assert!(queue.observe(40, at(0)));
        assert!(queue.consume(40));
        assert!(!queue.consume(40));
        assert!(!queue.observe(40, at(1)));
        assert!(queue.observe(41, at(1)));
        assert!(queue.begin_attempt(41, at(6)));
        assert!(queue.observe(42, at(6)));
        assert!(queue.retry_busy(42, at(11)));
        assert!(queue.observe(43, at(11)));
        // 旧内容的五秒窗口已结束；新复制不沿用旧的占用重试，而是开启新窗口。
        assert_eq!(queue.next(), Some((43, at(16))));
        assert!(!queue.retry_busy(42, at(11)));
        assert!(queue.is_current(43));
        assert!(!queue.is_current(42));
        assert!(!queue.begin_attempt(43, at(11) + BUSY_POLL));
        assert!(queue.begin_attempt(43, at(16)));
    }

    #[test]
    fn attempt_window_starts_at_the_latest_attempt() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut queue = Schedule::default();
        assert!(queue.observe(50, at(0)));
        assert!(queue.begin_attempt(50, at(5)));
        assert!(queue.observe(51, at(5)));
        assert_eq!(queue.next(), Some((51, at(10))));
        assert!(!queue.begin_attempt(51, at(9)));
        assert!(queue.begin_attempt(51, at(10)));
    }
}
