use std::time::{Duration, Instant};

use jchtools_welink_forwarding::greene_trans::CLIPBOARD_UPLOAD_INTERVAL as WINDOW;
const BUSY_LIMIT: Duration = Duration::from_secs(1);
const BUSY_POLL: Duration = Duration::from_millis(100);

struct Pending {
    sequence: u32,
    due: Instant,
    busy_until: Option<Instant>,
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
        if let Some(pending) = &mut self.pending {
            pending.sequence = sequence;
            pending.busy_until = None;
        } else {
            self.pending = Some(Pending {
                sequence,
                due: now + WINDOW,
                busy_until: None,
            });
        }
        true
    }

    pub(super) fn next(&self) -> Option<(u32, Instant)> {
        self.pending.as_ref().map(|pending| {
            let due = self
                .last_attempt
                .map_or(pending.due, |last| pending.due.max(last + WINDOW));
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
        let until = *pending.busy_until.get_or_insert(now + BUSY_LIMIT);
        if now >= until {
            self.pending = None;
            return false;
        }
        pending.due = (now + BUSY_POLL).min(until);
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
}
